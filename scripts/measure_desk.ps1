<#
.SYNOPSIS
    Times the routes an MCR desk polls, then the daemon's CPU under the desk's
    request rate (plan P17.30). For a scratch daemon on a seeded database.

.DESCRIPTION
    1. Per route: each route -Repeat times in sequence; min, median and p95 ms
       and the response bytes.
    2. Load: for -Seconds, every 5 s, -Desks times the Email tab's mix
       (/api/mails, /api/system/status, /api/jobs?view=late); every 8 s, -Desks
       times /api/mails/settled. The requests per minute and the daemon's CPU
       time over the window, as % of one core.

    The desks of the load run one after the other inside one loop: the same
    request rate as concurrent desks, not the same concurrency.

    The MCR routes are reached without signing in from an address in
    security.mcr_open_networks (127.0.0.1/32 on the scratch config).
    /api/jobs/mine needs a journalist session and is not timed here.

    Writes nothing to disk and never stops a process. Refuses a -BaseUrl that
    is not on this machine (127.0.0.1, localhost or [::1]).

.PARAMETER BaseUrl
    The scratch daemon, for example http://127.0.0.1:8091

.PARAMETER DaemonPid
    The scratch daemon's process id (its CPU time is read before and after).

.PARAMETER Seconds
    Length of the load window (default 300).

.PARAMETER Desks
    Desks the load stands for (default 1).

.PARAMETER Repeat
    Requests per route in the first part (default 20).

.EXAMPLE
    powershell -ExecutionPolicy Bypass -File .\scripts\measure_desk.ps1 -BaseUrl http://127.0.0.1:8091 -DaemonPid 1234 -Desks 3
#>

param(
    [Parameter(Mandatory = $true)]
    [string]$BaseUrl,
    [Parameter(Mandatory = $true)]
    [int]$DaemonPid,
    [int]$Seconds = 300,
    [int]$Desks = 1,
    [int]$Repeat = 20
)

$ErrorActionPreference = "Stop"
# The progress bar of Invoke-WebRequest costs more than the request itself.
$ProgressPreference = "SilentlyContinue"

$uri = $null
if (-not [Uri]::TryCreate($BaseUrl, [UriKind]::Absolute, [ref]$uri)) {
    Write-Error "-BaseUrl is not an absolute URL: $BaseUrl"
    exit 1
}
if (@("127.0.0.1", "localhost", "[::1]") -notcontains $uri.Host.ToLowerInvariant()) {
    Write-Error "-BaseUrl must be on this machine (127.0.0.1, localhost or [::1]), not $($uri.Host)"
    exit 1
}
if ($Seconds -lt 10 -or $Desks -lt 1 -or $Repeat -lt 1) {
    Write-Error "-Seconds must be at least 10, -Desks and -Repeat at least 1"
    exit 1
}
$base = $BaseUrl.TrimEnd("/")
$daemon = Get-Process -Id $DaemonPid -ErrorAction SilentlyContinue
if ($null -eq $daemon) {
    Write-Error "No process with id $DaemonPid"
    exit 1
}

# One GET: ms and response bytes; $null on an error (counted by the caller).
function Invoke-Timed([string]$Path) {
    $sw = [System.Diagnostics.Stopwatch]::StartNew()
    try {
        $r = Invoke-WebRequest -Uri ($base + $Path) -UseBasicParsing -TimeoutSec 30
        $sw.Stop()
        $bytes = 0
        if ($null -ne $r.RawContentStream) { $bytes = $r.RawContentStream.Length }
        return [pscustomobject]@{ Ms = $sw.Elapsed.TotalMilliseconds; Bytes = $bytes }
    } catch {
        $sw.Stop()
        Write-Warning "$Path : $($_.Exception.Message)"
        return $null
    }
}

function Get-Quantile([double[]]$Sorted, [double]$Q) {
    $i = [Math]::Ceiling($Q * $Sorted.Count) - 1
    if ($i -lt 0) { $i = 0 }
    return $Sorted[[int]$i]
}

$routes = @(
    "/api/mails?page=1&per_page=20",
    "/api/mails/settled",
    "/api/jobs?view=live&page=1&per_page=15",
    "/api/jobs?view=review&page=1&per_page=100",
    "/api/jobs?view=approval&page=1&per_page=100",
    "/api/jobs?view=completed&page=1&per_page=25",
    "/api/jobs?view=late",
    "/api/system/status"
)

Write-Host "Per route, $Repeat requests each, in sequence ($base):"
Write-Host ("  {0,-46} {1,9} {2,9} {3,9} {4,10} {5,7}" -f "route", "min ms", "median", "p95", "bytes", "errors")
foreach ($route in $routes) {
    $ms = New-Object System.Collections.Generic.List[double]
    $bytes = 0
    $errors = 0
    for ($i = 0; $i -lt $Repeat; $i++) {
        $t = Invoke-Timed $route
        if ($null -eq $t) { $errors++; continue }
        $ms.Add($t.Ms)
        $bytes = $t.Bytes
    }
    if ($ms.Count -eq 0) {
        Write-Host ("  {0,-46} {1,9} {2,9} {3,9} {4,10} {5,7}" -f $route, "-", "-", "-", "-", $errors)
        continue
    }
    $sorted = [double[]]($ms | Sort-Object)
    $n = $sorted.Count
    if ($n % 2 -eq 1) { $median = $sorted[($n - 1) / 2] } else { $median = ($sorted[$n / 2 - 1] + $sorted[$n / 2]) / 2 }
    Write-Host ("  {0,-46} {1,9:N1} {2,9:N1} {3,9:N1} {4,10} {5,7}" -f $route, $sorted[0], $median, (Get-Quantile $sorted 0.95), $bytes, $errors)
}

Write-Host ""
Write-Host "Load: $Desks desk(s) for $Seconds s. The desks run one after the other in one loop:"
Write-Host "the same request rate as $Desks concurrent desk(s), not the same concurrency."
$mix = @("/api/mails?page=1&per_page=20", "/api/system/status", "/api/jobs?view=late")
$requests = 0
$errors = 0
$cpuBefore = (Get-Process -Id $DaemonPid).TotalProcessorTime.TotalSeconds
$clock = [System.Diagnostics.Stopwatch]::StartNew()
$next5 = 0.0
$next8 = 0.0
while ($clock.Elapsed.TotalSeconds -lt $Seconds) {
    $now = $clock.Elapsed.TotalSeconds
    if ($now -ge $next5) {
        for ($d = 0; $d -lt $Desks; $d++) {
            foreach ($route in $mix) {
                $requests++
                if ($null -eq (Invoke-Timed $route)) { $errors++ }
            }
        }
        $next5 += 5
    }
    if ($now -ge $next8) {
        for ($d = 0; $d -lt $Desks; $d++) {
            $requests++
            if ($null -eq (Invoke-Timed "/api/mails/settled")) { $errors++ }
        }
        $next8 += 8
    }
    Start-Sleep -Milliseconds 100
}
$clock.Stop()
$cpuAfter = (Get-Process -Id $DaemonPid).TotalProcessorTime.TotalSeconds
$window = $clock.Elapsed.TotalSeconds
$cpu = $cpuAfter - $cpuBefore
Write-Host ("  window {0:N0} s, {1} request(s) ({2:N1} a minute), {3} error(s)" -f $window, $requests, ($requests * 60.0 / $window), $errors)
Write-Host ("  daemon CPU {0:N2} s over the window = {1:N2} % of one core" -f $cpu, ($cpu / $window * 100.0))
