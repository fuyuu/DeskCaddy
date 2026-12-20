-- 时间均为 UTC 毫秒。历史时间、来源、文件身份、散列未知时留 NULL。
-- 盒类型 0 旧快捷方式、1 映射、2 普通。可空图标尺寸与文件名开关表示继承。
CREATE TABLE boxes(
    id TEXT PRIMARY KEY, name TEXT NOT NULL, kind INTEGER NOT NULL CHECK(kind IN (0,1,2)),
    sort_order INTEGER NOT NULL UNIQUE CHECK(sort_order>=0),
    screen_id TEXT NOT NULL DEFAULT '', position_x INTEGER NOT NULL DEFAULT 0, position_y INTEGER NOT NULL DEFAULT 0,
    width INTEGER NOT NULL DEFAULT 0, height INTEGER NOT NULL DEFAULT 0,
    icon_size INTEGER CHECK(icon_size BETWEEN 16 AND 56),
    is_locked INTEGER NOT NULL DEFAULT 0 CHECK(is_locked IN (0,1)),
    is_collapsed INTEGER NOT NULL DEFAULT 0 CHECK(is_collapsed IN (0,1)),
    is_hidden INTEGER NOT NULL DEFAULT 0 CHECK(is_hidden IN (0,1)),
    is_archived INTEGER NOT NULL DEFAULT 0 CHECK(is_archived IN (0,1)),
    is_circular INTEGER NOT NULL DEFAULT 0 CHECK(is_circular IN (0,1)),
    diameter INTEGER NOT NULL DEFAULT 0,
    hide_title INTEGER NOT NULL DEFAULT 0 CHECK(hide_title IN (0,1)),
    show_filename INTEGER CHECK(show_filename IN (0,1)),
    alphabetical INTEGER NOT NULL DEFAULT 0 CHECK(alphabetical IN (0,1)),
    fixed_grid INTEGER NOT NULL DEFAULT 0 CHECK(fixed_grid IN (0,1)),
    classic INTEGER NOT NULL DEFAULT 0 CHECK(classic IN (0,1)),
    created_at INTEGER, updated_at INTEGER
) STRICT;

-- 条目类型 0 快捷方式、1 文件、2 目录、NULL 未知。保管方式 0 Items、1 映射、2 Vault。
-- 导入动作 0 映射、1 同卷移动、2 复制、3 生成链接、4 复制后移除。未知动作不可推断删除权。
-- 状态 0 正常、1 缺失、2 待完成、3 待核对。卷号以小端 8 字节保存。
CREATE TABLE items(
    id TEXT PRIMARY KEY, box_id TEXT NOT NULL REFERENCES boxes(id) ON DELETE RESTRICT,
    display_name TEXT NOT NULL, original_name TEXT NOT NULL, stored_name TEXT,
    item_kind INTEGER CHECK(item_kind IN (0,1,2)),
    storage_mode INTEGER NOT NULL CHECK(storage_mode IN (0,1,2)),
    import_action INTEGER CHECK(import_action BETWEEN 0 AND 4),
    source_path TEXT, stored_path TEXT, slot INTEGER CHECK(slot BETWEEN 0 AND 1000000),
    sort_order INTEGER NOT NULL CHECK(sort_order>=0),
    volume_id BLOB CHECK(length(volume_id)=8), file_id BLOB CHECK(length(file_id)=16), file_hash BLOB,
    status INTEGER NOT NULL DEFAULT 0 CHECK(status BETWEEN 0 AND 3),
    created_at INTEGER, updated_at INTEGER,
    CHECK((volume_id IS NULL)=(file_id IS NULL)),
    CHECK((storage_mode=1 AND stored_path IS NULL AND stored_name IS NULL AND source_path IS NOT NULL)
       OR (storage_mode<>1 AND stored_path IS NOT NULL AND stored_name IS NOT NULL))
) STRICT;
CREATE UNIQUE INDEX items_box_order ON items(box_id,sort_order);

-- 0 文本、1 布尔、2 整数、3 实数、4 未设置。ANY 保持原始 SQLite 类型。
CREATE TABLE settings(
    key TEXT PRIMARY KEY, value ANY, value_type INTEGER NOT NULL,
    updated_at INTEGER,
    CHECK((value_type=0 AND typeof(value)='text')
       OR (value_type=1 AND typeof(value)='integer' AND value IN (0,1))
       OR (value_type=2 AND typeof(value)='integer')
       OR (value_type=3 AND typeof(value)='real')
       OR (value_type=4 AND value IS NULL))
) STRICT;

-- 保留已删除盒的历史布局。预设存在标记另存 settings，空预设也可区分。
CREATE TABLE layout_presets(
    preset_index INTEGER NOT NULL CHECK(preset_index BETWEEN 0 AND 2), box_id TEXT NOT NULL,
    screen_id TEXT NOT NULL, position_x INTEGER NOT NULL, position_y INTEGER NOT NULL,
    width INTEGER NOT NULL, height INTEGER NOT NULL,
    is_locked INTEGER NOT NULL CHECK(is_locked IN (0,1)), is_collapsed INTEGER NOT NULL CHECK(is_collapsed IN (0,1)),
    is_circular INTEGER NOT NULL CHECK(is_circular IN (0,1)), diameter INTEGER NOT NULL,
    updated_at INTEGER, PRIMARY KEY(preset_index,box_id)
) STRICT;

-- 操作与备份独立保留历史 ID，不随盒或条目删除。
-- 类型 0 移入、1 还原、2 拖出、3 备份找回。阶段按方案 PREPARED 至 NEEDS_REVIEW 编为 0 至 8。
CREATE TABLE file_operations(
    id TEXT PRIMARY KEY, item_id TEXT, box_id TEXT,
    operation_type INTEGER NOT NULL CHECK(operation_type BETWEEN 0 AND 3),
    source_path TEXT, target_path TEXT, backup_path TEXT,
    phase INTEGER NOT NULL CHECK(phase BETWEEN 0 AND 8),
    expected_identity BLOB, target_identity BLOB, expected_hash BLOB, error_message TEXT,
    created_at INTEGER, updated_at INTEGER
) STRICT;
CREATE INDEX pending_operations ON file_operations(phase,updated_at) WHERE phase NOT IN (5,7);

-- 备份状态 0 可用、1 缺失、2 待验证。
CREATE TABLE backups(
    id TEXT PRIMARY KEY, item_id TEXT, original_name TEXT NOT NULL, original_path TEXT,
    backup_path TEXT NOT NULL, box_id TEXT, box_name TEXT, file_hash BLOB, created_at INTEGER,
    status INTEGER NOT NULL CHECK(status IN (0,1,2))
) STRICT;
CREATE INDEX backups_item ON backups(item_id,created_at);

-- 迁移状态 0 进行中、1 完成、2 失败。
CREATE TABLE migration_history(
    id TEXT PRIMARY KEY, source_version INTEGER, target_version INTEGER NOT NULL,
    source_hash BLOB, box_count INTEGER NOT NULL CHECK(box_count>=0),
    item_count INTEGER NOT NULL CHECK(item_count>=0),
    status INTEGER NOT NULL CHECK(status IN (0,1,2)), created_at INTEGER
) STRICT;
