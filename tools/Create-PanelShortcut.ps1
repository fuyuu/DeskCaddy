# 仅给当前用户创建控制面板入口，不覆盖已有的同名快捷方式。
$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath (Join-Path $PSScriptRoot 'DeskCaddy.exe')).Path
$desktop = [Environment]::GetFolderPath('DesktopDirectory')
$path = Join-Path $desktop 'DeskCaddy 控制面板.lnk'
$shell = New-Object -ComObject WScript.Shell
if (Test-Path -LiteralPath $path) {
    $existing = $shell.CreateShortcut($path)
    if ($existing.TargetPath -eq $exe -and $existing.Arguments -eq '--panel') {
        Write-Output $path
        return
    }
    throw "桌面已有同名快捷方式，已保留原文件。"
}
# 参数单独设置，避免程序所在目录包含空格时找不到可执行文件。
$link = $shell.CreateShortcut($path)
$link.TargetPath = $exe
$link.Arguments = '--panel'
$link.IconLocation = "$exe,0"
$link.WorkingDirectory = $PSScriptRoot
$link.Description = '打开 DeskCaddy 控制面板'
$link.Save()
$check = $shell.CreateShortcut($path)
if ($check.TargetPath -ne $exe -or $check.Arguments -ne '--panel') {
    throw '快捷方式回读失败'
}
Write-Output $path
