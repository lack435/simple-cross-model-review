<#
.SYNOPSIS
  Regression for #130 using synthetic files in a disposable local Perforce server.
  Also covers a pending delete: its removed content must be captured (follow-up to #151).
  Requires p4, p4d and cargo. No model calls or access to an existing depot.
#>
[CmdletBinding()]
param([string]$P4d = 'C:\Program Files\Perforce\DVCS\p4d.exe')

$ErrorActionPreference = 'Stop'
$root = Join-Path ([IO.Path]::GetTempPath()) ("cross-review-eol-" + [guid]::NewGuid())
$server = Join-Path $root 'server'
$workspace = Join-Path $root 'workspace'
New-Item -ItemType Directory -Path $server, $workspace | Out-Null
$saved = @{}
$settings = @{
    P4USER = 'eol-test'; P4CLIENT = 'eol-test'; P4CHARSET = 'utf8'; P4PASSWD = ''
    P4CONFIG = 'cross-review-no-config-' + [guid]::NewGuid()
    P4ENVIRO = (Join-Path $root 'p4enviro')
    P4TICKETS = (Join-Path $root 'p4tickets.txt')
    P4DIFF = ''; P4DIFFUNICODE = ''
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
    $password = 'Eol-' + [guid]::NewGuid().ToString('N').Substring(0, 12) + '-7a'
    "$password`n$password" | Invoke-TestP4 passwd | Out-Null
    $password | Invoke-TestP4 login | Out-Null
    @"
Client: eol-test
Owner: eol-test
Root: $workspace
LineEnd: unix
View:
    //depot/... //eol-test/...
"@ | Invoke-TestP4 client -i | Out-Null
    $utf8 = [Text.UTF8Encoding]::new($false)
    # Use a Unix-rendered client on Windows: this client version already tolerates LF in
    # a win/local client, but the inverse mismatch reliably exercises the same defect.
    $large = ((1..14000 | ForEach-Object { "unchanged line $_ padding to exceed the capture budget" }) -join "`n") + "`n"
    [IO.File]::WriteAllText((Join-Path $workspace 'a-eol-only.txt'), $large, $utf8)
    [IO.File]::WriteAllText((Join-Path $workspace 'b-mixed.txt'), $large + "semantic-before`n", $utf8)
    [IO.File]::WriteAllText((Join-Path $workspace 'c-whitespace.txt'), "space change`ntab change`n", $utf8)
    [IO.File]::WriteAllText((Join-Path $workspace 'd-deleted.txt'), "deleted-line-one`ndeleted-line-two`n", $utf8)
    Invoke-TestP4 add -t text "$workspace\..." | Out-Null
    Invoke-TestP4 submit -d 'Synthetic baseline' | Out-Null
    $created = @"
Change: new
Client: eol-test
User: eol-test
Description:
    Synthetic line-ending regression
"@ | Invoke-TestP4 change -i
    if (($created -join '') -notmatch 'Change (\d+) created') { throw 'No pending changelist was created.' }
    $env:CROSS_REVIEW_P4_TEST_CL = $Matches[1]
    Invoke-TestP4 edit -c $env:CROSS_REVIEW_P4_TEST_CL "$workspace\..." | Out-Null
    Invoke-TestP4 revert "$workspace\d-deleted.txt" | Out-Null
    Invoke-TestP4 delete -c $env:CROSS_REVIEW_P4_TEST_CL "$workspace\d-deleted.txt" | Out-Null
    [IO.File]::WriteAllText((Join-Path $workspace 'a-eol-only.txt'), $large.Replace("`n", "`r`n"), $utf8)
    [IO.File]::WriteAllText((Join-Path $workspace 'b-mixed.txt'), $large.Replace("`n", "`r`n") + "semantic-after`r`n", $utf8)
    [IO.File]::WriteAllText((Join-Path $workspace 'c-whitespace.txt'), "space  change`r`ntab`tchange`r`n", $utf8)

    $raw = (Invoke-TestP4 diff -du "$workspace\a-eol-only.txt") -join "`n"
    if ($raw.Length -lt 1500000) { throw "Fixture did not reproduce the whole-file diff ($($raw.Length) bytes): $($raw.Substring(0, [Math]::Min(500, $raw.Length)))" }
    Write-Host "Unfiltered EOL-only diff: $($raw.Length) characters (over the 1.5 MB cap)."
    # Exercise the actual capture, including its shared budget and no-op listing, rather
    # than merely proving that a hand-written p4 command supports the desired flags.
    Push-Location $PSScriptRoot
    try {
        $ErrorActionPreference = 'Continue' # cargo's ordinary progress is on stderr
        $output = (& cargo test live_capture_against_a_real_changelist -- --nocapture 2>&1 | Out-String)
        $testExit = $LASTEXITCODE
        $ErrorActionPreference = 'Stop'
    } finally { Pop-Location }
    if ($testExit -ne 0) { throw "Capture test failed:`n$output" }
    foreach ($expected in @(
        '(no textual changes vs the depot, ignoring line endings: //depot/a-eol-only.txt)',
        '+semantic-after', '+space  change', "+tab`tchange",
        '-deleted-line-one', '-deleted-line-two'
    )) {
        if (-not $output.Contains($expected)) { throw "Capture lost expected evidence: $expected" }
    }
    if ($output.Contains('live warning:')) { throw "Capture was incomplete:`n$output" }
    Write-Host 'PASS: EOL-only changes use no diff budget; mixed content, spaces and tabs survive capture; a deleted file shows its removed content.'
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
        [IO.Path]::GetFileName($resolved).StartsWith('cross-review-eol-')) {
        Remove-Item -LiteralPath $resolved -Recurse -Force
    }
}
