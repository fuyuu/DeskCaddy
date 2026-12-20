"""从 Release 二进制构建试用包，只收录明确列出的文件。"""
import hashlib
import struct
import sys
import zipfile
from pathlib import Path


def digest(data):
    return hashlib.sha256(data).hexdigest()


def package(arch):
    # 检查架构与内置数据库，避免误打包旧程序。
    machine, folder = {"x64": (0x8664, "target"), "x86": (0x14C, "target/i686-pc-windows-msvc")}[arch]
    exe = (Path(folder) / "release/deskcaddy.exe").read_bytes()
    assert struct.unpack_from("<H", exe, struct.unpack_from("<I", exe, 60)[0] + 4)[0] == machine
    assert b"SQLite format 3" in exe
    name = f"DeskCaddy-0.1.0-windows-{arch}-trial.3"
    files = {"DeskCaddy.exe": exe, "about.json": Path("assets/about.json").read_bytes(),
             "Create-PanelShortcut.ps1": Path("tools/Create-PanelShortcut.ps1").read_bytes()}
    # 用固定样例代替本机测试目录，避免携带用户状态。
    for mode, flags in [("严格隔离", ' --sandbox "%~dp0Sandbox"'),
                        ("预览控制面板", ' --preview "%~dp0PreviewData"'), ("日常使用", "")]:
        files[mode + ".cmd"] = ('@echo off\r\nstart "" "%~dp0DeskCaddy.exe" --panel' + flags + '\r\n').encode()
    for kind in ("普通盒", "映射盒"):
        files[f"Sandbox/Samples/试试{kind}.txt"] = f"这是用于测试{kind}的样例文件。".encode("utf-8-sig")
    files["使用说明.txt"] = (name + "\r\n完整解压后双击「严格隔离.cmd」，用 Sandbox\\Samples 内的样例测试。"
        "打开链接仍会实际启动目标。\r\n本试用版未签名，发布验收尚未完成。请仅使用隔离样例。"
        "直接启动 EXE 或使用「日常使用.cmd」会访问真实数据并将旧 JSON 迁移至 SQLite。"
        "升级前请退出旧版并备份数据与收纳文件，切勿用过期 JSON 回退。\r\n").encode("utf-8-sig")
    files["SHA256SUMS.txt"] = "".join(f"{digest(v)}  {k}\n" for k, v in files.items()).encode()
    # 写入后逐项复读，并生成外部校验文件。
    out = Path("dist") / (name + ".zip")
    out.parent.mkdir(exist_ok=True)
    with zipfile.ZipFile(out, "w", compression=zipfile.ZIP_DEFLATED) as archive:
        for path, data in files.items():
            archive.writestr(name + "/" + path, data)
    with zipfile.ZipFile(out) as archive:
        assert archive.testzip() is None
        assert all(archive.read(name + "/" + k) == v for k, v in files.items())
    checksum = f"{digest(out.read_bytes())}  {out.name}\n"
    out.with_suffix(".zip.sha256").write_bytes(checksum.encode())
    print(checksum)


if __name__ == "__main__":
    for target in sys.argv[1:] or ["x64", "x86"]:
        package(target)
