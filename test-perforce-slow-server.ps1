<#
.SYNOPSIS
  Regression for #244: a changelist with many files on a slow Perforce server.
  A p4.exe stand-in waits before each `p4 diff` and `p4 print`, then runs the real p4. With a
  one-second wait, 150 files must be captured whole. With a 25-second wait the 60-second limit must
  run out, and the warnings must say so, name how many files were missed, and account for a second
  changelist in the same call. Takes about two minutes, one of them the limit itself.
  Requires p4, p4d and cargo. No model calls or access to an existing depot.
#>
[CmdletBinding()]
param([string]$P4d = 'C:\Program Files\Perforce\DVCS\p4d.exe')

$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ("cross-review-slow-" + [guid]::NewGuid())
$server = Join-Path $root 'server'
$workspace = Join-Path $root 'workspace'
New-Item -ItemType Directory -Path $server, $workspace | Out-Null
$saved = @{}
$settings = @{
    P4USER = 'slow-test'; P4CLIENT = 'slow-test'; P4CHARSET = 'utf8'; P4PASSWD = ''
    P4CONFIG = 'cross-review-no-config-' + [guid]::NewGuid()
    P4ENVIRO = (Join-Path $root 'p4enviro')
    P4TICKETS = (Join-Path $root 'p4tickets.txt')
    P4DIFF = ''; P4DIFFUNICODE = ''
    SLOW_P4_REAL = (Get-Command p4.exe).Source; SLOW_P4_MS = '0'
    PATH = (Join-Path $root 'bin') + ';' + $env:PATH
    CROSS_REVIEW_P4_TEST_CWD = $workspace
    CROSS_REVIEW_P4_TEST_CL = ''
    CROSS_REVIEW_P4_TEST_SHELVED = ''
}
# Ask Windows for a free loopback port. The server must start successfully before use.
$listener = [Net.Sockets.TcpListener]::new([Net.IPAddress]::Loopback, 0)
$listener.Start()
$settings.P4PORT = "127.0.0.1:$($listener.LocalEndpoint.Port)"
$listener.Stop()
$process = $null
# Windows PowerShell writes a native command's piped stdin in [Console]::InputEncoding. On a
# host where that is UTF-8 with a BOM, p4 reads the BOM as part of the first spec field
# ("Unknown field name" for Client:) or of a password ("Password invalid.").
$savedInputEncoding = [Console]::InputEncoding
function Invoke-TestP4 {
    $result = @($input | & p4 @args)
    if ($LASTEXITCODE -ne 0) { throw "p4 $args failed ($LASTEXITCODE)" }
    $result
}
try {
    [Console]::InputEncoding = [Text.UTF8Encoding]::new($false)
    foreach ($name in $settings.Keys) {
        $saved[$name] = [Environment]::GetEnvironmentVariable($name, 'Process')
        [Environment]::SetEnvironmentVariable($name, $settings[$name], 'Process')
    }
    & $P4d -r $server -xi | Out-Null
    if ($LASTEXITCODE -ne 0) { throw 'Could not initialize the Unicode test server.' }
    # p4d 2026.1 is secure by default: it forces security=4 even over an explicit lower value,
    # stops autocreating users, and only lets a super user set a first password (then forces a
    # reset). Keep security=4 and restore the older defaults for the rest, so the test user is
    # created, sets its own password and logs in for a ticket. A no-op on pre-2026.1 servers.
    foreach ($configurable in 'dm.user.noautocreate=0', 'dm.user.resetpassword=0', 'dm.user.setinitialpasswd=1') {
        & $P4d -r $server "-cset $configurable" | Out-Null
        if ($LASTEXITCODE -ne 0) { throw "Could not set $configurable on the test server." }
    }
    $process = Start-Process -FilePath $P4d -ArgumentList @('-r', "`"$server`"", '-p', $settings.P4PORT, '-L', "`"$(Join-Path $root 'server.log')`"") -WindowStyle Hidden -PassThru
    Start-Sleep -Seconds 1
    if ($process.HasExited) { throw 'The disposable p4d did not start.' }
    # A throwaway password for a throwaway server, strong enough for security=4. It goes in on
    # stdin because security>=2 refuses 'p4 passwd -P'; the ticket lands in the isolated P4TICKETS.
    $password = 'Slow-' + [guid]::NewGuid().ToString('N').Substring(0, 12) + '-7a'
    "$password`n$password" | Invoke-TestP4 passwd | Out-Null
    $password | Invoke-TestP4 login | Out-Null
    @"
Client: slow-test
Owner: slow-test
Root: $workspace
LineEnd: unix
View:
    //depot/... //slow-test/...
"@ | Invoke-TestP4 client -i | Out-Null
    $utf8 = [Text.UTF8Encoding]::new($false)
    $names = 1..150 | ForEach-Object { 'f{0:d3}.txt' -f $_ }
    foreach ($name in $names + 'other.txt') {
        [IO.File]::WriteAllText((Join-Path $workspace $name), "before $name`n", $utf8)
    }
    Invoke-TestP4 add -t text "$workspace\..." | Out-Null
    Invoke-TestP4 submit -d 'Synthetic baseline' | Out-Null
    function New-TestChange {
        $created = @"
Change: new
Client: slow-test
User: slow-test
Description:
    Synthetic many-file change
"@ | Invoke-TestP4 change -i
        if (($created -join '') -notmatch 'Change (\d+) created') { throw 'No pending changelist was created.' }
        $Matches[1]
    }
    $many = New-TestChange
    $second = New-TestChange
    # 140 edits and 10 deletes, so both per-file commands are covered.
    Invoke-TestP4 edit -c $many "$workspace\f*.txt" | Out-Null
    Invoke-TestP4 revert "$workspace\f14*.txt" | Out-Null
    Invoke-TestP4 delete -c $many "$workspace\f14*.txt" | Out-Null
    Invoke-TestP4 edit -c $second "$workspace\other.txt" | Out-Null
    foreach ($name in ($names -notlike 'f14*') + 'other.txt') {
        [IO.File]::WriteAllText((Join-Path $workspace $name), "after $name`n", $utf8)
    }

    # Built last, so only the capture is slowed.
    New-Item -ItemType Directory -Path (Join-Path $root 'bin') | Out-Null
    Add-Type -OutputType ConsoleApplication -OutputAssembly (Join-Path $root 'bin\p4.exe') -TypeDefinition @'
using System; using System.Diagnostics; using System.Threading;
public static class SlowP4 {
    public static int Main(string[] args) {
        if (Array.IndexOf(args, "diff") >= 0 || Array.IndexOf(args, "print") >= 0)
            Thread.Sleep(int.Parse(Environment.GetEnvironmentVariable("SLOW_P4_MS")));
        string line = Environment.CommandLine;
        int end = line[0] == '"' ? line.IndexOf('"', 1) + 1 : line.IndexOf(' ');
        var start = new ProcessStartInfo(Environment.GetEnvironmentVariable("SLOW_P4_REAL"), line.Substring(end).Trim());
        start.UseShellExecute = false;
        using (var p = Process.Start(start)) { p.WaitForExit(); return p.ExitCode; }
    }
}
'@
    function Invoke-Capture([string]$Changes, [int]$DelayMs) {
        $env:CROSS_REVIEW_P4_TEST_CL = $Changes
        $env:SLOW_P4_MS = "$DelayMs"
        Push-Location $PSScriptRoot
        try {
            $ErrorActionPreference = 'Continue' # cargo's ordinary progress is on stderr
            $output = (& cargo test live_capture_against_a_real_changelist -- --nocapture 2>&1 | Out-String -Width 4096)
            $testExit = $LASTEXITCODE
            $ErrorActionPreference = 'Stop'
        } finally { Pop-Location }
        if ($testExit -ne 0) { throw "Capture test failed:`n$output" }
        $output
    }

    $output = Invoke-Capture $many 1000
    if ($output.Contains('live warning:')) { throw "A slow capture of 150 files was incomplete:`n$output" }
    foreach ($name in $names) {
        $expected = if ($name -like 'f14*') { "-before $name" } else { "+after $name" }
        if (-not $output.Contains($expected)) { throw "Capture lost expected evidence: $expected" }
    }
    Write-Host 'PASS: 150 files at one second each were captured whole.'

    $output = Invoke-Capture "$many,$second" 25000
    $warnings = ($output -split "`r?`n" | Where-Object { $_ -match 'live warning:' }) -join "`n"
    foreach ($expected in 'reached its 60-second time limit: 134 of 150 edited or deleted text files were not read',
        "1 of 2 requested changelist(s) were not captured", "$second (the capture reached its 60-second time limit)") {
        if (-not $warnings.Contains($expected)) { throw "A warning is missing: $expected`n$warnings" }
    }
    if ($warnings -match 'no output|could not be run') { throw "A timeout still reads like a Perforce fault:`n$warnings" }
    Write-Host 'PASS: a capture that ran out of time says so, and does not drop the other changelist silently.'
} finally {
    if ($process -and -not $process.HasExited) { Stop-Process -Id $process.Id; $process.WaitForExit() }
    [Console]::InputEncoding = $savedInputEncoding
    foreach ($name in $saved.Keys) {
        if ($null -eq $saved[$name]) {
            Remove-Item -LiteralPath "Env:$name" -ErrorAction SilentlyContinue
        } else {
            [Environment]::SetEnvironmentVariable($name, $saved[$name], 'Process')
        }
    }
    # Delete only the unique directory created above, after checking its parent and name.
    $resolved = [IO.Path]::GetFullPath($root)
    if ([IO.Path]::GetDirectoryName($resolved).TrimEnd('\') -eq [IO.Path]::GetTempPath().TrimEnd('\') -and
        [IO.Path]::GetFileName($resolved).StartsWith('cross-review-slow-')) {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
