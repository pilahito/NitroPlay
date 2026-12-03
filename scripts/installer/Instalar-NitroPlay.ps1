# NitroPlay: instalador opcional para una primera instalación por usuario.
# Ejecutar con Windows PowerShell, con el EXE y SHA256SUMS.txt de la misma versión al lado.
[CmdletBinding(SupportsShouldProcess=$true)]
param(
    [string]$Destination,
    [switch]$NoLaunch,
    [switch]$NoShortcut
)
Set-StrictMode -Version Latest
$ErrorActionPreference = 'Stop'
if ([Environment]::OSVersion.Platform -ne [PlatformID]::Win32NT) {
    throw 'Este instalador solo está disponible en Windows.'
}
$assetName = 'NitroPlay-windows-x64.exe'
$source = Join-Path $PSScriptRoot $assetName
$checksums = Join-Path $PSScriptRoot 'SHA256SUMS.txt'
if (!(Test-Path -LiteralPath $source -PathType Leaf) -or !(Test-Path -LiteralPath $checksums -PathType Leaf)) {
    throw 'Coloca el ejecutable oficial y SHA256SUMS.txt de la misma versión junto a este script.'
}
$checksumLines = @(Get-Content -LiteralPath $checksums | Where-Object {
    $_ -match '^\s*[a-fA-F0-9]{64}\s+\*?NitroPlay-windows-x64\.exe\s*$'
})
if ($checksumLines.Count -ne 1) { throw 'El archivo no contiene un SHA-256 único para NitroPlay.' }
$expected = [regex]::Match($checksumLines[0], '[a-fA-F0-9]{64}').Value
if ((Get-FileHash -LiteralPath $source -Algorithm SHA256).Hash -ne $expected) {
    throw 'El SHA-256 no coincide. No se instaló nada.'
}
$desktop = [Environment]::GetFolderPath([Environment+SpecialFolder]::DesktopDirectory)
$defaultDir = Join-Path $env:LOCALAPPDATA 'Programs\NitroPlay'
$markerDir = Join-Path $env:LOCALAPPDATA 'NitroPlay'
$marker = Join-Path $markerDir 'InstallPath.txt'
$existing = @((Join-Path $desktop 'NitroPlay.exe'), (Join-Path $defaultDir 'NitroPlay.exe'))
if (Test-Path -LiteralPath $marker -PathType Leaf) {
    $record = (Get-Content -LiteralPath $marker -TotalCount 1).Trim()
    if ([IO.Path]::IsPathRooted($record)) { $existing += $record }
}
if ((Get-Process -Name 'NitroPlay' -ErrorAction SilentlyContinue) -or
    @($existing | Where-Object { Test-Path -LiteralPath $_ -PathType Leaf }).Count -gt 0) {
    throw 'Ya hay una copia de NitroPlay. Para actualizarla sin duplicados, usa Novedades dentro de la aplicación.'
}
if ([string]::IsNullOrWhiteSpace($Destination)) {
    Add-Type -AssemblyName System.Windows.Forms
    $dialog = [System.Windows.Forms.FolderBrowserDialog]::new()
    $dialog.Description = 'Selecciona la carpeta donde quieres instalar NitroPlay.'
    $dialog.ShowNewFolderButton = $true
    $dialog.SelectedPath = Split-Path -Parent $defaultDir
    try {
        if ($dialog.ShowDialog() -ne [System.Windows.Forms.DialogResult]::OK) {
            Write-Host 'Instalación cancelada.'
            return
        }
        $Destination = $dialog.SelectedPath
    } finally { $dialog.Dispose() }
}
$Destination = [IO.Path]::GetFullPath($Destination)
$exe = Join-Path $Destination 'NitroPlay.exe'
if (Test-Path -LiteralPath $exe) {
    throw 'Ya existe NitroPlay en esa carpeta. Usa Novedades dentro de la aplicación para actualizar.'
}
$programs = [Environment]::GetFolderPath([Environment+SpecialFolder]::Programs)
$link = Join-Path $programs 'NitroPlay.lnk'
if (!$NoShortcut -and (Test-Path -LiteralPath $link)) {
    throw 'Ya existe un acceso de NitroPlay en Inicio. Conserva la instalación actual y usa Novedades.'
}
if (!$PSCmdlet.ShouldProcess($exe, 'Instalar NitroPlay para el usuario actual')) { return }
[void][IO.Directory]::CreateDirectory($Destination)
$staging = Join-Path $Destination ('NitroPlay.' + [Guid]::NewGuid().ToString('N') + '.tmp')
try {
    [IO.File]::Copy($source, $staging, $false)
    if ((Get-FileHash -LiteralPath $staging -Algorithm SHA256).Hash -ne $expected) {
        throw 'El archivo copiado no conserva el SHA-256 esperado.'
    }
    [IO.File]::Move($staging, $exe)
} finally {
    if (Test-Path -LiteralPath $staging) { Remove-Item -LiteralPath $staging -Force }
}
try {
    [void][IO.Directory]::CreateDirectory($markerDir)
    [IO.File]::WriteAllText($marker, $exe, [Text.UTF8Encoding]::new($false))
} catch {
    Write-Warning 'NitroPlay se instaló, pero no se pudo guardar la ubicación de instalación.'
}
if (!$NoShortcut) {
    try {
        $shell = New-Object -ComObject WScript.Shell
        $shortcut = $shell.CreateShortcut($link)
        $shortcut.TargetPath = $exe
        $shortcut.WorkingDirectory = $Destination
        $shortcut.Description = 'NitroPlay'
        $shortcut.Save()
    } catch { Write-Warning 'No se pudo crear el acceso de Inicio. Puedes abrir el ejecutable directamente.' }
}
Write-Host "NitroPlay listo en: $exe"
if (!$NoLaunch) { Start-Process -FilePath $exe -WorkingDirectory $Destination }
