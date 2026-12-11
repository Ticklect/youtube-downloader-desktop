# Measure visible-window latency and CPU/working set after a fixed settling period.
# Pass a JPEG to exercise a synthetic 1,000-video library with distinct file paths.
param(
    [Parameter(Mandatory=$true)][string]$Executable,
    [string]$Thumbnail,
    [int]$WarmRuns = 5
)
$ErrorActionPreference = 'Stop'
$exe = (Resolve-Path -LiteralPath $Executable).Path
$root = Join-Path $PSScriptRoot ('..\dist\smoke-runs\bench-' + [guid]::NewGuid().ToString('N'))
$root = [IO.Path]::GetFullPath($root)
$session = Join-Path $root 'YouTube Downloader Desktop'
$images = Join-Path $session 'thumbnails'
New-Item -ItemType Directory -Path $images -Force | Out-Null
if ($Thumbnail) {
    $jpeg = [IO.File]::ReadAllBytes((Resolve-Path -LiteralPath $Thumbnail).Path)
    $videos = @(foreach ($i in 0..999) {
        $id = $i.ToString('D11')
        [IO.File]::WriteAllBytes((Join-Path $images ($id + '.jpg')), $jpeg)
        @{video=@{id=$id; title="Example video $i"; duration='9:56'};selected=$false}
    })
    $state = @{schema=1;theme='red';channel_name='Example Creator';channel_url='https://www.youtube.com/@ExampleCreator/videos';folder='C:\Downloads';videos=$videos;jobs=@()}
    [IO.File]::WriteAllText((Join-Path $session 'session.json'), ($state | ConvertTo-Json -Compress -Depth 8), (New-Object Text.UTF8Encoding($false)))
}
$oldData = $env:LOCALAPPDATA
$oldPreview = $env:YTD_UI_SMOKE_PREVIEW
try {
    $env:LOCALAPPDATA = $root
    $env:YTD_UI_SMOKE_PREVIEW = '1'
    for ($i=0; $i -le $WarmRuns; $i++) {
        $timer = [Diagnostics.Stopwatch]::StartNew()
        $process = Start-Process -FilePath $exe -PassThru
        try {
            do {
                Start-Sleep -Milliseconds 10
                $process.Refresh()
                if ($process.HasExited -or $timer.Elapsed.TotalSeconds -gt 20) { throw 'No visible application window' }
            } until ($process.MainWindowTitle -like 'YouTube Downloader*Desktop*')
            $visible = $timer.ElapsedMilliseconds
            Start-Sleep -Seconds 4
            $process.Refresh()
            [pscustomobject]@{
                Run = $i
                VisibleMs = $visible
                CpuMs = $process.TotalProcessorTime.TotalMilliseconds
                WorkingSetKiB = [int]($process.WorkingSet64 / 1KB)
                DataPath = $root
            }
        } finally {
            if (!$process.HasExited) {
                [void]$process.CloseMainWindow()
                if (!$process.WaitForExit(5000)) { throw "Benchmark process $($process.Id) did not close" }
            }
        }
    }
} finally {
    $env:LOCALAPPDATA = $oldData
    $env:YTD_UI_SMOKE_PREVIEW = $oldPreview
}
