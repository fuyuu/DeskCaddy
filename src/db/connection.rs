use crate::{links, session::Paths};
use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, Transaction, TransactionBehavior};
use std::{fs, path::PathBuf, time::Duration};

/// 由文件写入者独占，等待锁的操作只能在写入线程执行。
pub(crate) struct Database {
    pub(super) paths: Paths,
    pub(super) conn: Connection,
    path: PathBuf,
}

/// 没有活跃日志时，预览期间以 Windows 共享模式拒绝写入或替换，直到 SQLite 关闭。
pub(crate) struct Reader {
    conn: Connection,
    _guard: Option<fs::File>,
}
impl std::ops::Deref for Reader {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        &self.conn
    }
}

impl Database {
    #[cfg(test)]
    pub(super) fn open(paths: &Paths) -> Result<Self> {
        Self::open_mode(paths, "wal")
    }

    // 仅供隔离测试比较回滚日志和 WAL。
    #[cfg(test)]
    pub(super) fn open_mode(paths: &Paths, mode: &str) -> Result<Self> {
        Self::open_at(paths, paths.database()?, mode, true)
    }

    fn checked_file(paths: &Paths, path: PathBuf, write: bool) -> Result<PathBuf> {
        paths.check()?;
        let path = paths.checked_path(&path)?;
        ensure!(
            path.starts_with(paths.checked_path(&paths.data)?),
            "数据库路径越界"
        );
        links::inspect(paths, path.parent().context("数据库缺少父目录")?, true)?;
        // SQLite 可能在打开时恢复旧日志，必须提前检查所有伴随文件及硬链接。
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut name = path.as_os_str().to_owned();
            name.push(suffix);
            let file = paths.checked_path(&PathBuf::from(name))?;
            if file.try_exists()? {
                links::inspect(paths, &file, false)
                    .with_context(|| format!("数据库文件不安全 {}", file.display()))?;
                ensure!(
                    !write || !fs::metadata(&file)?.permissions().readonly(),
                    "数据库文件只读 {}",
                    file.display()
                );
            }
        }
        Ok(path)
    }

    /// 预览只读元数据，不切换日志模式、不创建数据库。
    pub(crate) fn reader(paths: &Paths) -> Result<Reader> {
        use rusqlite::OpenFlags;
        use std::os::windows::fs::OpenOptionsExt;
        use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
        let path = Self::checked_file(paths, paths.database()?, false)?;
        let wal = paths.data.join("deskcaddy.db-wal");
        let shm = paths.data.join("deskcaddy.db-shm");
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY;
        let (conn, guard) = if wal.try_exists()? && shm.try_exists()? {
            // 活跃连接存在时必须读取 WAL 中已提交的最新内容。
            (Connection::open_with_flags(&path, flags)?, None)
        } else {
            let pin = fs::File::options()
                .read(true)
                .share_mode(FILE_SHARE_READ.0)
                .open(&path)?;
            links::inspect_handle(&pin, &path, false)?;
            ensure!(
                !wal.try_exists()?
                    && !shm.try_exists()?
                    && !paths.data.join("deskcaddy.db-journal").try_exists()?,
                "数据库仍有待处理日志，请先重新加载"
            );
            // 无伴随日志且已禁止写入，immutable 可避免只读连接创建新的 WAL 和 SHM。
            let plain = crate::session::shell_path(&path)?;
            let file = plain
                .to_str()
                .context("数据库路径无法无损编码")?
                .replace('\\', "/")
                .replace('%', "%25")
                .replace('#', "%23")
                .replace('?', "%3f");
            let uri = format!("file:///{file}?immutable=1");
            (
                Connection::open_with_flags(uri, flags | OpenFlags::SQLITE_OPEN_URI)?,
                Some(pin),
            )
        };
        conn.busy_timeout(Duration::ZERO)?;
        ensure!(
            super::schema::version(&conn)? == super::schema::CURRENT,
            "主库版本不可用"
        );
        super::migration::completed(&conn)?;
        Ok(Reader {
            conn,
            _guard: guard,
        })
    }

    /// 候选库和主库均先核对归属。读取已有库时禁止隐式新建。
    pub(super) fn open_at(paths: &Paths, path: PathBuf, mode: &str, create: bool) -> Result<Self> {
        ensure!(matches!(mode, "wal" | "delete"), "未知日志模式");
        let path = Self::checked_file(paths, path, true)?;
        // 先用只读句柄识别未来版本，避免改写其日志模式。
        if path.try_exists()? {
            let probe =
                Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
                    .with_context(|| format!("读取数据库版本失败 {}", path.display()))?;
            probe.busy_timeout(Duration::ZERO)?;
            let v = super::schema::version(&probe)?;
            if !create {
                ensure!(v == super::schema::CURRENT, "主库版本 {v} 不可用");
                super::migration::completed(&probe)?;
            }
        }
        let conn = if create {
            Connection::open(&path)
        } else {
            Connection::open_with_flags(&path, rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE)
        }
        .with_context(|| format!("打开数据库失败 {}", path.display()))?;
        super::schema::version(&conn)?;
        Self::configure(&conn, mode, if create { 3000 } else { 0 })
            .with_context(|| format!("配置数据库失败 {}", path.display()))?;
        Ok(Self {
            conn,
            path,
            paths: paths.clone(),
        })
    }

    /// 逐连接设置并复读，拒绝静默降级或意外使用默认值。
    fn configure(conn: &Connection, mode: &str, wait_ms: i32) -> Result<()> {
        // 正式保存可能由消息线程发起，遇锁立即返回，不能在界面等待。
        conn.busy_timeout(Duration::from_millis(wait_ms as u64))?;
        conn.pragma_update(None, "journal_mode", mode)?;
        conn.pragma_update(None, "foreign_keys", 1)?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "cache_size", -1024)?;
        let journal: String = conn.pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        ensure!(journal == mode, "journal_mode 实际为 {journal}");
        for (key, expected) in [
            ("busy_timeout", wait_ms),
            ("foreign_keys", 1),
            ("synchronous", 2),
            ("cache_size", -1024),
        ] {
            let value: i32 = conn.pragma_query_value(None, key, |row| row.get(0))?;
            ensure!(value == expected, "{key} 实际为 {value}，预期 {expected}");
        }
        Ok(())
    }

    /// 先取得写锁，再执行调用方的变更。闭包返回错误时由事务析构回滚。
    pub(super) fn transaction<T>(
        &mut self,
        change: impl FnOnce(&Transaction<'_>) -> Result<T>,
    ) -> Result<T> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .with_context(|| format!("开始写事务失败 {}", self.path.display()))?;
        let result = change(&tx)?;
        tx.commit()
            .with_context(|| format!("提交事务失败 {}", self.path.display()))?;
        Ok(result)
    }

    /// 消耗连接，确保重启验证使用新的 SQLite 句柄。
    pub(super) fn close(self) -> Result<()> {
        self.conn
            .close()
            .map_err(|(_, err)| err)
            .with_context(|| format!("关闭数据库失败 {}", self.path.display()))
    }
}
