# Measure the Tauri spike's memory on Windows and print a Markdown table.
# Usage: scripts\measure-ui-memory.ps1 [-NoGpu] [-Bin path-to-spike.exe]
# Private Working Set is summed over the app and its descendant msedgewebview2.exe processes.
# Gate (UI budget = 100 MB total - 30 MB idle core): PASS <= 70, SOFT 70-100, HARD FAIL > 100.
param(
    [switch]$NoGpu,
    [string]$Bin = 'furrowly-tauri-spike\src-tauri\target\release\furrowly-tauri-spike.exe'
)
$ErrorActionPreference = 'Stop'
Set-Location (Join-Path $PSScriptRoot '..')

if (-not (Test-Path $Bin)) {
    Write-Error "$Bin not found; run 'cargo tauri build --no-bundle' in furrowly-tauri-spike first."
    exit 2
}
$Bin = (Resolve-Path $Bin).Path
if ($NoGpu) { $env:WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS = '--disable-gpu' }

Add-Type -AssemblyName System.Windows.Forms
Add-Type -AssemblyName Microsoft.VisualBasic

$runs = 3
$waitS = 10

function Get-Tree([int]$RootPid) {
    $all = Get-CimInstance Win32_Process
    $ids = New-Object System.Collections.Generic.List[int]
    $ids.Add($RootPid)
    for ($i = 0; $i -lt $ids.Count; $i++) {
        foreach ($c in $all | Where-Object { $_.ParentProcessId -eq $ids[$i] }) { $ids.Add([int]$c.ProcessId) }
    }
    $all | Where-Object { $ids -contains [int]$_.ProcessId }
}

# Returns total/app/web/gpu/net/other in MB for the running app tree.
function Get-Sample([int]$AppPid) {
    $perf = @{}
    Get-CimInstance Win32_PerfFormattedData_PerfProc_Process | ForEach-Object { $perf[[int]$_.IDProcess] = [double]$_.WorkingSetPrivate }
    $s = [ordered]@{ total = 0.0; app = 0.0; web = 0.0; gpu = 0.0; net = 0.0; other = 0.0 }
    foreach ($p in Get-Tree $AppPid) {
        $id = [int]$p.ProcessId
        if ($id -ne $AppPid -and $p.Name -ne 'msedgewebview2.exe') { continue }
        $mb = $perf[$id] / 1MB
        $s.total += $mb
        if ($id -eq $AppPid) { $s.app += $mb }
        elseif ($p.CommandLine -match '--type=renderer') { $s.web += $mb }
        elseif ($p.CommandLine -match '--type=gpu-process') { $s.gpu += $mb }
        elseif ($p.CommandLine -match 'network\.mojom\.NetworkService') { $s.net += $mb }
        else { $s.other += $mb }
    }
    $s
}

function Get-Median($values) {
    $sorted = @($values | Sort-Object)
    $sorted[[int][math]::Floor(($sorted.Count - 1) / 2)]
}

$samples = @()
for ($i = 1; $i -le $runs; $i++) {
    [Console]::Error.WriteLine("run ${i}/${runs}: launching")
    $proc = Start-Process -FilePath $Bin -PassThru
    try {
        Start-Sleep -Seconds $waitS
        if ($proc.HasExited) { throw 'app exited early' }
        [Microsoft.VisualBasic.Interaction]::AppActivate($proc.Id)
        Start-Sleep -Seconds 2
        # The spike ignores an empty query, so type one before Enter.
        [System.Windows.Forms.SendKeys]::SendWait('furrowly{ENTER}')
        Start-Sleep -Seconds $waitS
        $samples += , (Get-Sample $proc.Id)
    }
    finally {
        Get-Tree $proc.Id | ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
        Start-Sleep -Seconds 3
    }
}

$m = @{}
foreach ($k in 'total', 'app', 'web', 'gpu', 'net', 'other') {
    $m[$k] = '{0:N1}' -f (Get-Median ($samples | ForEach-Object { $_[$k] }))
}
$t = [double](Get-Median ($samples | ForEach-Object { $_['total'] }))
$gate = if ($t -le 70) { 'PASS' } elseif ($t -le 100) { 'SOFT' } else { 'HARD FAIL' }
$gpuMode = if ($NoGpu) { 'off' } else { 'default' }

"### Windows ($([Environment]::OSVersion.Version)), median of $runs runs, GPU $gpuMode"
''
'| Phase | Total (MB) | App | Web content | GPU | Network | Other |'
'| --- | --- | --- | --- | --- | --- | --- |'
"| Window open after a search | $($m.total) | $($m.app) | $($m.web) | $($m.gpu) | $($m.net) | $($m.other) |"
'| Window destroyed (Rust shell only) | n/a | n/a | n/a | n/a | n/a | n/a |'
''
'Columns are per-column medians, so they need not sum to the total. Window-destroyed row skipped: the spike has no close-window command.'
''
"Gate (window open, total vs 70 MB UI budget): **$gate** (PASS <= 70, SOFT 70-100, HARD FAIL > 100)"
