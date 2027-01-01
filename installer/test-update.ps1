# Installs the MSI, updates it the way the update button does, and checks the result: in the usual
# folder, coming from the last version that knew no other one, and in folders the user chose.
# It installs frame-rust for the current user, so it only runs on a throw-away CI machine.
param([string]$Program = "target/release/frame-ui.exe")

$ErrorActionPreference = 'Stop'
if (-not $env:CI) { throw 'this installs software: run it only in CI' }

$work = Join-Path $env:RUNNER_TEMP 'update-test'
$stage = Join-Path $work 'stage'
New-Item -ItemType Directory -Force -Path (Join-Path $stage 'bin') | Out-Null
Copy-Item $Program (Join-Path $stage 'frame-rust.exe')
Copy-Item LICENSE, THIRD_PARTY_NOTICES.txt $stage

function New-Msi([string]$version) {
    $out = Join-Path $work "frame-rust-v$version-win64-setup.msi"
    wix build installer/frame-rust.wxs -ext WixToolset.UI.wixext -ext WixToolset.Util.wixext `
        -d "Version=$version" -d "StageDir=$stage" -d "IconPath=crates/ui/assets/app.ico" `
        -arch x64 -o $out | Out-Host
    if ($LASTEXITCODE -ne 0) { throw "wix build $version failed" }
    $out
}

$logs = Join-Path $env:LOCALAPPDATA 'frame-rust\logs'
$updateLog = Join-Path $logs 'update.log'
$appLog = Join-Path $logs 'frame-rust.log'
$desktopShortcut = Join-Path ([Environment]::GetFolderPath('Desktop')) 'frame-rust.lnk'
$startShortcut = Join-Path ([Environment]::GetFolderPath('Programs')) 'frame-rust\frame-rust.lnk'

$usual = Join-Path $env:LOCALAPPDATA 'Programs\frame-rust'
# A space and letters of other alphabets, outside the profile, and then another one.
$chosen = Join-Path $env:SystemDrive ('Apps of mine\{0}al{1}{2}ma {3}\frame-rust' -f [char]0xC7, [char]0x131, [char]0x15F, [char]0x684C)
$second = Join-Path $env:SystemDrive 'Tools\wallpapers'
$folders = $usual, $chosen, $second

function Get-Entries {
    @(Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*',
        'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\*' -ErrorAction SilentlyContinue |
        Where-Object { $_.DisplayName -eq 'frame-rust' })
}

function Get-NotedFolder {
    (Get-ItemProperty 'HKCU:\Software\frame-rust' -ErrorAction SilentlyContinue).InstallFolder
}

# One installation, in this folder and in no other one.
function Assert-Installed([string]$folder, [string]$version, [switch]$Old) {
    $entries = Get-Entries
    if ($entries.Count -ne 1) { throw "expected one installed frame-rust, found $($entries.Count)" }
    if ($entries[0].DisplayVersion -ne $version) { throw "expected $version, found $($entries[0].DisplayVersion)" }
    foreach ($file in 'frame-rust.exe', 'bin\frame-tools.exe', 'bin\libmpv-2.dll') {
        if (-not (Test-Path -LiteralPath (Join-Path $folder $file))) { throw "$file is not in $folder" }
    }
    foreach ($other in $folders | Where-Object { $_ -ne $folder }) {
        if (Test-Path -LiteralPath (Join-Path $other 'frame-rust.exe')) { throw "a second copy is in $other" }
    }
    # Not WScript.Shell, which cannot read letters outside the system's code page.
    $menu = (New-Object -ComObject Shell.Application).NameSpace((Split-Path $startShortcut))
    $target = $menu.ParseName((Split-Path $startShortcut -Leaf)).GetLink.Path
    if ($target -ne (Join-Path $folder 'frame-rust.exe')) { throw "the start menu opens $target" }
    if (-not $Old -and (Get-NotedFolder) -ne "$folder\") { throw "the noted folder is '$(Get-NotedFolder)'" }
}

function Invoke-Msi([string]$arguments) {
    $setup = Start-Process msiexec.exe -ArgumentList $arguments -Wait -PassThru
    if ($setup.ExitCode -ne 0) { throw "msiexec $arguments failed: $($setup.ExitCode)" }
}

# Presses the update button of the program in $folder, as far as the installer is concerned.
function Update-InApp([string]$folder, [string]$msi) {
    $exe = Join-Path $folder 'frame-rust.exe'
    Remove-Item $updateLog, $appLog -Force -ErrorAction SilentlyContinue
    # Where the app downloads an update to.
    $updates = Join-Path $env:TEMP 'frame-rust-updates'
    New-Item -ItemType Directory -Force -Path $updates | Out-Null
    $download = Join-Path $updates (Split-Path $msi -Leaf)
    Copy-Item $msi $download

    # Not -Wait: that would also wait for the helper and the program it starts.
    $app = Start-Process $exe -ArgumentList '--install-update', "`"$download`"" -PassThru
    if (-not $app.WaitForExit(30000)) { throw 'the program did not exit after starting the updater' }
    $deadline = (Get-Date).AddMinutes(3)
    while (-not ((Test-Path $updateLog) -and (Select-String -Path $updateLog -Pattern 'Relaunching' -Quiet))) {
        if ((Get-Date) -gt $deadline) {
            if (Test-Path $updateLog) { Get-Content $updateLog }
            throw 'the updater did not finish'
        }
        Start-Sleep -Seconds 1
    }
    Get-Content $updateLog -Encoding utf8
    if (-not (Select-String -Path $updateLog -Pattern 'msiexec exited with code 0' -Quiet)) { throw 'msiexec failed' }
    if (Test-Path $download) { throw 'the downloaded installer was not removed' }

    # The new version runs from the same folder, and takes itself for an installed one: a portable
    # one would be updated in another way.
    $deadline = (Get-Date).AddSeconds(40)
    while (-not ((Test-Path $appLog) -and (Select-String -Path $appLog -Pattern 'startup completed.*portable=false' -Quiet))) {
        if ((Get-Date) -gt $deadline) {
            if (Test-Path $appLog) { Get-Content $appLog }
            throw 'the updated program did not start as an installed one'
        }
        Start-Sleep -Seconds 1
    }
    $running = @(Get-Process frame-rust -ErrorAction SilentlyContinue)
    if ($running.Count -ne 1 -or $running[0].Path -ne $exe) { throw "running: $($running.Path -join ', ')" }
    $running | Stop-Process -Force
    Start-Sleep -Milliseconds 500
}

function Uninstall {
    Invoke-Msi "/x $((Get-Entries)[0].PSChildName) /qn /norestart"
    if ((Get-Entries).Count -ne 0 -or (Get-NotedFolder)) { throw 'something is left after uninstalling' }
    foreach ($folder in $folders) {
        if (Test-Path -LiteralPath $folder) { throw "$folder is left after uninstalling" }
    }
}

Write-Host '== 3.9.0, the last version without a choice, updates itself to this one'
$released = Join-Path $work 'released.msi'
Invoke-WebRequest 'https://github.com/aliumutidiz/frame-rust/releases/download/v3.9.0/frame-rust-v3.9.0-win64-setup.msi' -OutFile $released
Invoke-Msi "/i `"$released`" /qn /norestart"
Assert-Installed $usual '3.9.0' -Old
# The worker and the video library as released. Windows Installer compares file versions: a
# stand-in without one counts as older than the installed file and would not be put in its place.
Copy-Item (Join-Path $usual 'bin\*') (Join-Path $stage 'bin')
$first, $next, $third, $fourth, $last = '99.0.1', '99.0.2', '99.0.3', '99.0.4', '99.0.5' | ForEach-Object { New-Msi $_ }
# Fresh install creates the desktop shortcut; deleting it before updating must keep it absent (#291).
if (-not (Test-Path $desktopShortcut)) { throw 'fresh install did not create desktop shortcut' }
Remove-Item -Force $desktopShortcut
Update-InApp $usual $first
Assert-Installed $usual '99.0.1'

Write-Host '== and once more, now with the folder noted'
Update-InApp $usual $next
Assert-Installed $usual '99.0.2'
if (Test-Path $desktopShortcut) { throw 'update recreated a deleted desktop shortcut (#291)' }
Uninstall

Write-Host '== a chosen folder is kept by two updates'
Invoke-Msi "/i `"$first`" /qn /norestart INSTALLFOLDER=`"$chosen`""
Assert-Installed $chosen '99.0.1'
Update-InApp $chosen $next
Assert-Installed $chosen '99.0.2'
Update-InApp $chosen $third
Assert-Installed $chosen '99.0.3'

Write-Host '== another folder chosen in a newer installer moves it, and is kept from then on'
Invoke-Msi "/i `"$fourth`" /qn /norestart INSTALLFOLDER=`"$second`""
Assert-Installed $second '99.0.4'
Update-InApp $second $last
Assert-Installed $second '99.0.5'
Uninstall

Write-Host '== a noted folder on a drive that is gone is not used'
New-Item 'HKCU:\Software\frame-rust' -Force | Out-Null
Set-ItemProperty 'HKCU:\Software\frame-rust' InstallFolder 'Q:\gone\frame-rust\'
Invoke-Msi "/i `"$first`" /passive /norestart"
Assert-Installed $usual '99.0.1'
Uninstall

Write-Host 'every update stayed in its folder and started again'
