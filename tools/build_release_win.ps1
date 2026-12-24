# Compila visor_roles V3 (release) y empaqueta ZIP portable + instalador Inno Setup (si ISCC está disponible).
$ErrorActionPreference = "Stop"

$Root = Split-Path -Parent $PSScriptRoot
$VisorDir = Join-Path $Root "visor_roles"
$DistDir = Join-Path $Root "dist"
$Version = "3.1.0"

# Asegurar Cargo en PATH
$cargoBin = Join-Path $env:USERPROFILE ".cargo\bin"
if ((Test-Path $cargoBin) -and ($env:PATH -notlike "*$cargoBin*")) {
    $env:PATH = "$cargoBin;$env:PATH"
}
if (-not (Get-Command cargo -ErrorAction SilentlyContinue)) {
    throw "No se encontró 'cargo'. Instala Rust desde https://rustup.rs"
}

# Auto-detectar MSVC + Windows SDK (requerido por rusqlite bundled y linking Windows)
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
    $cands = Get-ChildItem "C:\Program Files*\Microsoft Visual Studio\*\*\VC\Tools\MSVC\*" -Directory -ErrorAction SilentlyContinue | Sort-Object FullName -Descending
    if ($cands) { $msvcDir = $cands[0].FullName }
}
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
    Write-Host "MSVC: $msvcDir | Windows SDK: $sdkVer" -ForegroundColor DarkGray
}

Push-Location $VisorDir
try {
    cargo build --release
} finally {
    Pop-Location
}

$ExeSrc = Join-Path $VisorDir "target\release\visor_roles.exe"
if (-not (Test-Path $ExeSrc)) {
    throw "No se generó $ExeSrc"
}

$PortableStage = Join-Path $DistDir "VisorRoles-v$Version-win64"
New-Item -ItemType Directory -Force -Path $DistDir | Out-Null
if (Test-Path $PortableStage) { Remove-Item -Recurse -Force $PortableStage }
New-Item -ItemType Directory -Force -Path $PortableStage | Out-Null

Copy-Item $ExeSrc (Join-Path $PortableStage "Visor de Roles.exe") -Force
Copy-Item (Join-Path $Root "README.md") (Join-Path $PortableStage "README.md") -Force
Copy-Item (Join-Path $Root "LICENSE") (Join-Path $PortableStage "LICENSE") -Force
Copy-Item (Join-Path $Root "config\remates_tgr.example.csv") (Join-Path $PortableStage "remates_tgr.example.csv") -Force
Set-Content -Path (Join-Path $PortableStage "portable.flag") -Value "portable" -Encoding UTF8

$ZipOut = Join-Path $DistDir "VisorRoles-v$Version-win64-portable.zip"
if (Test-Path $ZipOut) { Remove-Item -Force $ZipOut }
Compress-Archive -Path "$PortableStage\*" -DestinationPath $ZipOut -CompressionLevel Optimal
Remove-Item -Recurse -Force $PortableStage -ErrorAction SilentlyContinue
Write-Host "Portable ZIP creado: $ZipOut" -ForegroundColor Green

# Actualizar acceso directo local (100% PowerShell, sin Python)
$LnkPath = Join-Path $Root "Visor de Roles.lnk"
$WshShell = New-Object -ComObject WScript.Shell
$Shortcut = $WshShell.CreateShortcut($LnkPath)
$Shortcut.TargetPath = $ExeSrc
$Shortcut.WorkingDirectory = $Root
$IconPath = Join-Path $VisorDir "assets\visor_roles.ico"
if (Test-Path $IconPath) { $Shortcut.IconLocation = "$IconPath,0" }
$Shortcut.Description = "Visor de Roles Prediales SII (V3 Nacional)"
$Shortcut.Save()
Write-Host "Acceso directo actualizado: $LnkPath" -ForegroundColor Green

# Compilar instalador Inno Setup si ISCC.exe está disponible
$iscc = Get-Command iscc -ErrorAction SilentlyContinue
if (-not $iscc) {
    foreach ($cand in @(
        "${env:ProgramFiles(x86)}\Inno Setup 6\ISCC.exe",
        "$env:ProgramFiles\Inno Setup 6\ISCC.exe"
    )) {
        if (Test-Path $cand) { $iscc = $cand; break }
    }
}
if ($iscc) {
    & $iscc (Join-Path $PSScriptRoot "installer.iss")
    Write-Host "Instalador Inno Setup generado en $DistDir" -ForegroundColor Green
} else {
    Write-Host "Nota: Inno Setup (ISCC.exe) no instalado localmente. GitHub Actions (release.yml) lo genera automáticamente." -ForegroundColor Yellow
}

