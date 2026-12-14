# Installs issai, updates it, searches, and uninstalls it. For the elevated, throwaway computers
# that the workflows run on.
$ErrorActionPreference = 'Stop'
if (-not $env:GITHUB_ACTIONS) { throw 'this would uninstall issai from your computer' }

$dir = "$env:ProgramFiles\issai"
$app = 'HKLM:\Software\Microsoft\Windows\CurrentVersion\Uninstall\issai'
$link = "$env:ProgramData\Microsoft\Windows\Start Menu\Programs\issai.lnk"
$data = "$env:ProgramData\issai"
function Confirm-That($what, $ok) {
    if (-not $ok) { throw "failed: $what" }
    "ok: $what"
}

foreach ($round in 'installs', 'updates') {
    $setup = Start-Process target\release\issai-setup.exe /quiet -PassThru -Wait
    Confirm-That $round ($setup.ExitCode -eq 0)
    Confirm-That 'the service runs' ((Get-Service issai).Status -eq 'Running')
    foreach ($name in 'issai.exe', 'issai-gui.exe') {
        $same = (Get-FileHash "$dir\$name").Hash -eq (Get-FileHash "target\release\$name").Hash
        Confirm-That "$name is the one that was built" $same
    }
    $libraries = @(Get-ChildItem "$dir\issai-explorer*.dll")
    $same = $libraries.Count -eq 1 -and (Get-FileHash $libraries[0]).Hash -eq (Get-FileHash target\explorer\issai_explorer.dll).Hash
    Confirm-That 'the part for Windows Explorer is the one that was built' $same
    Confirm-That 'it is in the Start menu' (Test-Path $link)
    Confirm-That 'it is listed under Apps' ((Get-ItemProperty $app).DisplayName -eq 'issai')
}

$deadline = (Get-Date).AddMinutes(2)
do {
    Start-Sleep 1
    $found = & "$dir\issai.exe" find notepad.exe
} until ("$found" -match 'System32\\notepad\.exe' -or (Get-Date) -gt $deadline)
Confirm-That 'it finds a file' ("$found" -match 'System32\\notepad\.exe')
$asked = '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"search","arguments":{"query":"notepad.exe"}}}'
$answer = $asked | & "$dir\issai.exe" mcp
Confirm-That 'Claude can search' ("$answer" -match 'System32\\\\notepad\.exe')
$space = & "$dir\issai.exe" space "$env:SystemRoot"
Confirm-That 'it adds up what folders take' ("$space" -match 'System32\\' -and $LASTEXITCODE -eq 0)
$asked = '{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"cleanup_candidates","arguments":{}}}'
$answer = $asked | & "$dir\issai.exe" mcp
Confirm-That 'Claude can ask what takes up space' ("$answer" -match 'Nothing was deleted')

# As Settings does it.
Invoke-Expression "& $((Get-ItemProperty $app).UninstallString)"
Confirm-That 'uninstalls' ($LASTEXITCODE -eq 0)
Confirm-That 'the service is gone' (-not (Get-Service issai -ErrorAction SilentlyContinue))
Confirm-That 'it is no longer under Apps' (-not (Test-Path $app))
Confirm-That 'it is no longer in the Start menu' (-not (Test-Path $link))
Confirm-That 'the saved indexes are gone' (-not (Test-Path $data))
# The uninstaller cannot delete itself while it runs; Windows does on the next start.
Confirm-That 'the programs are gone' (-not (Test-Path "$dir\issai*"))
exit 0
