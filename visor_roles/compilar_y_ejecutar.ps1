# Compila y ejecuta visor_roles en modo release.
# Auto-detecta cualquier instalación de Visual Studio (BuildTools/Community/Pro/Enterprise)
# y el Windows SDK más reciente para evitar el error LNK1181: kernel32.lib.
$ErrorActionPreference = "Stop"

# Asegurar Cargo en PATH
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $cargoBin) -and ($env:PATH -notlike "*$cargoBin*")) {
    $env:PATH = "$cargoBin;$env:PATH"
}

if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "No se encontró 'cargo'. Instala Rust desde https://rustup.rs y vuelve a intentar."
}

# Detectar MSVC automáticamente (BuildTools, Community, Professional, Enterprise)
$msvcDir = $null
$vswhere = "${env:ProgramFiles(x86)}\Microsoft Visual Studio\Installer\vswhere.exe"
if (Test-Path $vswhere) {
    $vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath
    if ($vsPath) {
        $vcTools = Join-Path $vsPath "VC\Tools\MSVC"
        if (Test-Path $vcTools) {
            $msvcDir = (Get-ChildItem $vcTools -Directory | Sort-Object Name -Descending | Select-Object -First 1).FullName
        }
    }
}

if (-not $msvcDir) {
    $msvcCandidates = Get-ChildItem "C:\Program Files*\Microsoft Visual Studio\*\*\VC\Tools\MSVC" -Directory -ErrorAction SilentlyContinue |
        Sort-Object FullName -Descending
    if ($msvcCandidates) {
        $msvcDir = $msvcCandidates[0].FullName
    }
}

# Detectar Windows SDK
$sdkRoot = "${env:ProgramFiles(x86)}\Windows Kits\10"
$sdkLibBase = Join-Path $sdkRoot "Lib"
$sdkVer = $null
if (Test-Path $sdkLibBase) {
    $sdkVer = (Get-ChildItem $sdkLibBase -Directory | Sort-Object Name -Descending | Select-Object -First 1).Name
}

if ($msvcDir -and $sdkVer) {
    $env:PATH = "$msvcDir\bin\Hostx64\x64;$env:PATH"
    $env:LIB = "$msvcDir\lib\x64;$sdkRoot\Lib\$sdkVer\um\x64;$sdkRoot\Lib\$sdkVer\ucrt\x64"
    $env:INCLUDE = "$msvcDir\include;$sdkRoot\Include\$sdkVer\ucrt;$sdkRoot\Include\$sdkVer\um;$sdkRoot\Include\$sdkVer\shared"
    Write-Host "MSVC detectado: $msvcDir" -ForegroundColor DarkGray
    Write-Host "Windows SDK:    $sdkVer" -ForegroundColor DarkGray
} else {
    Write-Warning "No se detectaron rutas explícitas de MSVC/Windows SDK; se usarán las del entorno."
}

Set-Location $PSScriptRoot
cargo run --release
