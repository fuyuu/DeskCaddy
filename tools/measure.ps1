#requires -Version 7.2
# 仅在新建的隔离根测量本次启动的 Release 进程，不清空工作集，不发送全局输入。
param([switch]$Smoke,[switch]$BaselineOnly,[switch]$DeviceProbe,[string]$Label='baseline',
      [ValidateSet('standard','empty','host')][string]$Fixture='standard')
$ErrorActionPreference='Stop'
Set-StrictMode -Version Latest
# 在全新的辅助进程中单独比较创建 D3D11 硬件设备前后的私有内存，不计入主程序验收。
if($DeviceProbe){
    Add-Type -TypeDefinition @'
using System;
using System.Diagnostics;
using System.Runtime.InteropServices;
public static class DeskDeviceProbe {
    [DllImport("d3d11.dll")] static extern int D3D11CreateDevice(IntPtr adapter,int driver,IntPtr software,
        uint flags,IntPtr levels,uint n,uint sdk,out IntPtr device,out uint level,out IntPtr context);
    public static long[] Sample() {
        using(var p=Process.GetCurrentProcess()){
            p.Refresh();
            long warm=p.PrivateMemorySize64;
            p.Refresh();
            long start=p.PrivateMemorySize64;
            // 与项目的硬件驱动、BGRA 支持、默认适配器和默认特性级别相同。
            Marshal.ThrowExceptionForHR(D3D11CreateDevice(IntPtr.Zero,1,IntPtr.Zero,32,IntPtr.Zero,0,7,out var d,out var level,out var c));
            try {
                p.Refresh();
                long end=p.PrivateMemorySize64;
                return new long[]{start,end,end-start};
            } finally {Marshal.Release(c);Marshal.Release(d);}
        }
    }
}
'@
    $values=[DeskDeviceProbe]::Sample()
    [pscustomobject]@{pid=$PID;before=$values[0];after=$values[1];delta=$values[2]}
    return
}
if ($Label -notmatch '^[a-zA-Z0-9_-]+$') {throw '无效的测量标签'}
if ($Fixture -ne 'standard' -and !$BaselineOnly) {throw '对照组只用于单独诊断，需指定 -BaselineOnly'}
$repo=Split-Path $PSScriptRoot -Parent
$exe=Join-Path $repo 'target/release/deskcaddy.exe'
$run=$Label+'-'+(Get-Date -Format 'yyyyMMdd-HHmmss')+'-'+[guid]::NewGuid().ToString('N').Substring(0,6)
$root=Join-Path $repo "scratch/perf/$run"
$out=if($Smoke){Join-Path $root 'smoke'}else{Join-Path $repo "docs/perf-data/$run"}
$null=New-Item -ItemType Directory -Path $out -Force
$null=New-Item -ItemType Directory -Path "$root/DeskCaddy/Items" -Force
$settle=if($Smoke){2}else{60}
$count=if($Smoke){2}else{60}
$cycles=if($BaselineOnly){0}elseif($Smoke){2}else{1000}
$cores=[Environment]::ProcessorCount
# 只按 PID 和本程序类名定位盒窗。控制窗位于 HWND_MESSAGE 下，所有消息均有超时。
if(-not ('DeskMeasure' -as [type])){
Add-Type -TypeDefinition @'
using System;
using System.Collections.Generic;
using System.Runtime.InteropServices;
using System.Text;
public static class DeskMeasure {
    delegate bool Callback(IntPtr hwnd,IntPtr unused);
    [DllImport("user32.dll")] static extern bool EnumWindows(Callback cb,IntPtr arg);
    [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr w,out int pid);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern int GetClassName(IntPtr w,StringBuilder name,int n);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern IntPtr FindWindowEx(IntPtr parent,IntPtr prev,string name,string title);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern IntPtr SendMessageTimeout(IntPtr w,uint msg,IntPtr a,IntPtr b,uint flags,uint timeout,out IntPtr result);
    [DllImport("user32.dll",CharSet=CharSet.Unicode)] static extern IntPtr GetProp(IntPtr w,string name);
    [DllImport("user32.dll")] public static extern uint GetDpiForWindow(IntPtr w);
    [DllImport("user32.dll")] public static extern bool IsWindowVisible(IntPtr w);
    [DllImport("user32.dll")] public static extern uint GetGuiResources(IntPtr process,uint kind);
    [StructLayout(LayoutKind.Sequential)] struct Rect {public int x,y,r,b;}
    [DllImport("user32.dll")] static extern bool GetClientRect(IntPtr w,out Rect rect);
    [DllImport("user32.dll")] static extern IntPtr SetThreadDpiAwarenessContext(IntPtr ctx);
    static bool Match(IntPtr w,int pid,string name,bool prefix=false){
        GetWindowThreadProcessId(w,out var owner);
        var s=new StringBuilder(256);
        if(owner!=pid || GetClassName(w,s,256)==0)return false;
        return prefix?s.ToString().StartsWith(name):s.ToString()==name;
    }
    public static IntPtr[] Boxes(int pid){
        var list=new List<IntPtr>();
        EnumWindows((h,x)=>{if(Match(h,pid,"DeskCaddy.Host"))list.Add(h);return true;},IntPtr.Zero);
        return list.ToArray();
    }
    public static IntPtr Control(int pid){
        IntPtr w=IntPtr.Zero;
        while((w=FindWindowEx(new IntPtr(-3),w,null,null))!=IntPtr.Zero)
            if(Match(w,pid,@"Local\DeskCaddy-",true))return w;
        return IntPtr.Zero;
    }
    public static void Send(int pid,IntPtr w,uint msg,int a=0,int b=0){
        if(!Match(w,pid,"DeskCaddy.Host")&&!Match(w,pid,@"Local\DeskCaddy-",true))throw new Exception("窗口已失效");
        if(SendMessageTimeout(w,msg,(IntPtr)a,(IntPtr)b,2,10000,out var result)==IntPtr.Zero)throw new Exception("消息超时");
    }
    public static int Height(IntPtr w){
        var old=SetThreadDpiAwarenessContext((IntPtr)(-4));
        try {if(!GetClientRect(w,out var r))throw new Exception("无法读取客户区");return r.b;}
        finally {if(old!=IntPtr.Zero)SetThreadDpiAwarenessContext(old);}
    }
    public static int Mode(IntPtr w)=>GetProp(w,"DeskCaddy.Measure.Mode").ToInt32();
}
'@
}
# 每盒 34、33、33 项，使用独立的 .url 文件，只读取图标，不打开任何链接。
$boxes=foreach($i in 0..2){
    if($Fixture -eq 'host'){break}
    $items=foreach($n in 1..(33+[int]($i -eq 0))){
        if($Fixture -eq 'empty'){break}
        $id=[guid]::NewGuid().ToString()
        $name="样例-$i-$n.url"
        $folder="$root/DeskCaddy/Items/$id"
        $null=New-Item -ItemType Directory -Path $folder
        [IO.File]::WriteAllText("$folder/$name","[InternetShortcut]"+[Environment]::NewLine+"URL=about:blank#$id"+[Environment]::NewLine)
        @{id=$id;name=$name;missing=$false}
    }
    @{id=[guid]::NewGuid().ToString();name="性能样例 $i";items=@($items);
      layout=@{screen="primary";x=20+340*$i;y=30;width=320;height=200;locked=$false;collapsed=$false}}
}
$boxCount=if($Fixture -eq 'host'){0}else{3}
$shortcut=switch($Fixture){'host'{'Ctrl+Alt+Shift+F9'} 'empty'{'Ctrl+Alt+Shift+F10'} default{'Ctrl+Alt+Shift+F11'}}
@{schema=1;base=@{boxes=@($boxes);resident=$true;desktop_gesture=$false;hotkey=$shortcut;
 appearance=@{opacity=55;radius_dip=18.0;frosted=$true};backup=$null}} | ConvertTo-Json -Depth 10 | Set-Content -LiteralPath "$root/DeskCaddy/state.json" -Encoding utf8NoBOM
$start=[Diagnostics.ProcessStartInfo]::new($exe)
$start.UseShellExecute=$false
$start.CreateNoWindow=$true
$start.ArgumentList.Add('--sandbox')
$start.ArgumentList.Add($root)
$start.Environment['DESKCADDY_MEASURE']='1'
$start.RedirectStandardError=$true
$proc=[Diagnostics.Process]::Start($start)
$errors=$proc.StandardError.ReadToEndAsync()
$control=[IntPtr]::Zero
$watch=[Diagnostics.Stopwatch]::StartNew()
Write-Output "Run=$run PID=$($proc.Id) Output=$out"
function Read-DeskCounters {
    $proc.Refresh()
    if($proc.HasExited){throw "测量进程提前退出 $($proc.ExitCode)"}
    [pscustomobject]@{
        utc=[datetime]::UtcNow.ToString('o');pid=$proc.Id;elapsed_s=$watch.Elapsed.TotalSeconds
        private_bytes=$proc.PrivateMemorySize64;working_bytes=$proc.WorkingSet64
        cpu_s=$proc.TotalProcessorTime.TotalSeconds;handles=$proc.HandleCount
        gdi=[DeskMeasure]::GetGuiResources($proc.Handle,0);user=[DeskMeasure]::GetGuiResources($proc.Handle,1)
    }
}
# 按目标高度确认每个动画真正结束，未到终点不计入开合次数。
function Set-DeskFold([IntPtr]$window,[bool]$fold) {
    $height=[int][Math]::Round($(if($fold){36}else{200})*[DeskMeasure]::GetDpiForWindow($window)/96.0,[MidpointRounding]::AwayFromZero)
    if([DeskMeasure]::Height($window) -eq $height){return}
    [DeskMeasure]::Send($proc.Id,$window,0x201,1,0x000c0014)
    [DeskMeasure]::Send($proc.Id,$window,0x202,0,0x000c0014)
    $deadline=$watch.Elapsed.TotalSeconds+6
    while([DeskMeasure]::Height($window) -ne $height){
        if($watch.Elapsed.TotalSeconds -gt $deadline){throw "折叠高度不符，期望 $height，实际 $([DeskMeasure]::Height($window))"}
        # 外部采样器在动画中间也读取计数，附加的采样点仅参与峰值统计。
        if($script:trackPeaks){
            $proc.Refresh()
            $script:peakPrivate=[math]::Max($script:peakPrivate,$proc.PrivateMemorySize64)
            $script:peakWorking=[math]::Max($script:peakWorking,$proc.WorkingSet64)
        }
        Start-Sleep -Milliseconds 12
    }
    # 整数像素可能比动画定态早一帧到达终点，预留定时器间隔并等待消息处理结束。
    Start-Sleep -Milliseconds 24
    [DeskMeasure]::Send($proc.Id,$window,0,0,0)
    if([DeskMeasure]::Height($window) -ne $height){throw '开合后高度未稳定'}
}
function Measure-DeskState([string]$phase,[string]$state){
    $hidden=$state -eq 'hidden'
    [DeskMeasure]::Send($proc.Id,$control,0x8004,$(if($hidden){2}else{0}),0)
    if(!$hidden){foreach($window in $windows){Set-DeskFold $window ($state -eq 'folded')}}
    Write-Output "$phase $state settle=$settle count=$count $(Get-Date -Format o)"
    Start-Sleep -Seconds $settle
    $prev=Read-DeskCounters
    $begin=$prev.elapsed_s
    $rows=for($n=1;$n -le $count;$n++){
        $ms=[math]::Ceiling(1000*($begin+$n-$watch.Elapsed.TotalSeconds))
        if($ms -gt 0){Start-Sleep -Milliseconds $ms}
        $row=Read-DeskCounters
        $modes=foreach($win in $windows){
            if([DeskMeasure]::IsWindowVisible($win) -eq $hidden){throw '盒窗显隐状态发生变化'}
            $expected=if($state -eq 'folded'){36}else{200}
            if([math]::Abs([DeskMeasure]::Height($win)-$expected*[DeskMeasure]::GetDpiForWindow($win)/96.0) -gt 1){throw '盒窗尺寸发生变化'}
            [DeskMeasure]::Mode($win)
        }
        $dt=$row.elapsed_s-$prev.elapsed_s
        $row | Add-Member -NotePropertyMembers @{phase=$phase;state=$state;sample=$n;interval_s=$dt;
          cpu_pct=100*($row.cpu_s-$prev.cpu_s)/($cores*$dt);modes=$modes -join '/';
          dpi=($windows | ForEach-Object {[DeskMeasure]::GetDpiForWindow($_)}) -join '/'}
        $prev=$row
        $row
    }
    $rows | Export-Csv "$out/samples.csv" -Append -Encoding utf8
    $private=$rows | Measure-Object private_bytes -Average -Maximum
    $working=$rows | Measure-Object working_bytes -Average -Maximum
    $mode=($rows.modes|Sort-Object -Unique) -join ','
    $result=[pscustomobject]@{phase=$phase;state=$state;count=$rows.Count;mode=$mode;
        private_mean=[math]::Round($private.Average,2);private_peak=$private.Maximum;
        working_mean=[math]::Round($working.Average,2);working_peak=$working.Maximum;
        cpu_pct=[math]::Round(($rows|Measure-Object cpu_pct -Average).Average,6);
        handles=$rows[-1].handles;gdi=$rows[-1].gdi;user=$rows[-1].user
        verdict=$(if($Smoke){'smoke'}elseif($Fixture -ne 'standard'){'control'}elseif($mode -ne '2/2/2'){'degraded'}elseif($private.Average -le 60000000){'pass'}else{'over'})}
    $result|Export-Csv "$out/summary.csv" -Append
    Write-Output ($result|ConvertTo-Json -Compress)
}
$script:trackPeaks=$false
try {
    do {
        Start-Sleep -Milliseconds 200
        if($proc.HasExited){throw "启动失败 $($proc.ExitCode)"}
        $control=[DeskMeasure]::Control($proc.Id)
        $windows=[DeskMeasure]::Boxes($proc.Id)
        if($watch.Elapsed.TotalSeconds -gt 45){throw "窗口初始化超时，盒窗数 $($windows.Length)，控制窗 $control"}
    }until($control -ne [IntPtr]::Zero -and $windows.Length -eq $boxCount -and ($boxCount -eq 0 -or [DeskMeasure]::IsWindowVisible($windows[0])))
    $meta=@{run=$run;pid=$proc.Id;windows=[Environment]::OSVersion.VersionString;cores=$cores;
       dpi=@($windows|ForEach-Object {[DeskMeasure]::GetDpiForWindow($_)});modes=@($windows|ForEach-Object {[DeskMeasure]::Mode($_)});
       sha256=(Get-FileHash -LiteralPath $exe).Hash;cycles=$cycles;settle=$settle;count=$count;fixture=$Fixture;boxes=$boxCount;items=$(if($Fixture -eq 'standard'){100}else{0})}
    $meta | ConvertTo-Json | Set-Content "$out/meta.json"
    Write-Output ($meta|ConvertTo-Json -Compress)
    if($Fixture -ne 'standard'){
        Measure-DeskState 'control' 'expanded'
        return
    }
    foreach($phase in 'before','after'){
        foreach($state in 'hidden','folded','expanded'){Measure-DeskState $phase $state}
        if($phase -eq 'after' -or $BaselineOnly){break}
        # 每轮对一个盒执行折叠和展开，三个盒轮转，分别记录两个终点的资源占用。
        $script:trackPeaks=$true
        $stress=for($i=1;$i -le $cycles;$i++){
            $win=$windows[($i-1)%3]
            foreach($fold in $true,$false){
                $script:peakPrivate=[long]0
                $script:peakWorking=[long]0
                $oldHeight=[DeskMeasure]::Height($win)
                Set-DeskFold $win $fold
                if([DeskMeasure]::Height($win) -eq $oldHeight){throw '开合未发生'}
                $snap=Read-DeskCounters
                $snap|Add-Member -NotePropertyMembers @{cycle=$i;folded=$fold;
                    private_peak=[math]::Max($script:peakPrivate,$snap.private_bytes)
                    working_peak=[math]::Max($script:peakWorking,$snap.working_bytes)}
                $snap
            }
            if($i%100 -eq 0){Write-Host "cycles=$i handles=$($snap.handles) private=$($snap.private_bytes)"}
        }
        $stress | Export-Csv "$out/cycles.csv"
        $script:trackPeaks=$false
    }
} finally {
    # 只向自己启动的进程请求正常退出，不按进程名结束其他实例。
    if(!$proc.HasExited -and $control -ne [IntPtr]::Zero){
        [DeskMeasure]::Send($proc.Id,$control,0x8001,0,0)
        if(!$proc.WaitForExit(15000)){throw '测量实例未及时退出'}
    }
    if($proc.HasExited){$errors.Result | Set-Content "$out/stderr.txt"}
    $proc.Dispose()
}
