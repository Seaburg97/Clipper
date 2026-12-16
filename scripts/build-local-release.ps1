param(
    [string]$FxcPath = $env:GPUI_FXC_PATH,
    [string]$TargetDir = '',
    [ValidateSet('local', 'release')]
    [string]$Profile = 'release'
)
$ErrorActionPreference = 'Stop'
$projectRoot = Split-Path -Parent $PSScriptRoot
$cacheRoot = Join-Path $projectRoot '.build-cache'
if (-not $TargetDir) { $TargetDir = Join-Path $cacheRoot 'cargo-target' }
if (-not [IO.Path]::IsPathRooted($TargetDir)) { $TargetDir = Join-Path $projectRoot $TargetDir }
$TargetDir = [IO.Path]::GetFullPath($TargetDir)
if (-not $TargetDir.StartsWith($projectRoot + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw 'Build cache must stay inside the project directory.'
}
if ($TargetDir -match '[^\x00-\x7F]') { throw 'GNU build cache must use an ASCII path.' }
for ($parent = $TargetDir; $parent -ne $projectRoot; $parent = Split-Path -Parent $parent) {
    if ((Test-Path -LiteralPath $parent) -and ((Get-Item -LiteralPath $parent -Force).Attributes -band [IO.FileAttributes]::ReparsePoint)) {
        throw "Build cache cannot use a directory link: $parent"
    }
}
if (-not $FxcPath) {
    $candidate = Join-Path $cacheRoot 'tools\fxc\fxc.exe'
    if (Test-Path -LiteralPath $candidate) { $FxcPath = $candidate }
}
$projectCargoHome = Join-Path $cacheRoot 'cargo-home'
$projectRustupHome = Join-Path $cacheRoot 'rustup-home'
$cargo = Join-Path $projectCargoHome 'bin\cargo.exe'
if (-not (Test-Path -LiteralPath $cargo)) {
    $configuredCargoHome = if ($env:CARGO_HOME) { $env:CARGO_HOME } else { Join-Path $env:USERPROFILE '.cargo' }
    $cargo = Join-Path $configuredCargoHome 'bin\cargo.exe'
}
$mingw = Join-Path $env:USERPROFILE 'scoop\apps\mingw\current\bin'
$savedPath = $env:Path
$savedCargoHome = $env:CARGO_HOME
$savedRustupHome = $env:RUSTUP_HOME
$savedFxc = $env:GPUI_FXC_PATH
$savedTemp = $env:TEMP
$savedTmp = $env:TMP
try {
    if (Test-Path -LiteralPath (Join-Path $projectCargoHome 'bin\cargo.exe')) {
        $env:CARGO_HOME = $projectCargoHome
    }
    if (Test-Path -LiteralPath (Join-Path $projectRustupHome 'settings.toml') -PathType Leaf) {
        $env:RUSTUP_HOME = $projectRustupHome
    }
    $tempDir = Join-Path $cacheRoot 'tmp'
    New-Item -ItemType Directory -Force -Path $tempDir | Out-Null
    $env:TEMP = $tempDir
    $env:TMP = $tempDir
    if (Test-Path -LiteralPath $mingw) { $env:Path = "$mingw;$env:Path" }
    if ($FxcPath) {
        if (-not (Test-Path -LiteralPath $FxcPath)) { throw "Shader compiler missing: $FxcPath" }
        $env:GPUI_FXC_PATH = $FxcPath
        $env:Path = "$(Split-Path -Parent $FxcPath);$env:Path"
    }
    # Keep real build files inside the project, without external junctions.
    New-Item -ItemType Directory -Force -Path $TargetDir | Out-Null
    $linker = Join-Path $mingw 'x86_64-w64-mingw32-gcc.exe'
    if (-not (Test-Path -LiteralPath $linker)) { throw "GNU linker missing: $linker" }
    & $cargo +stable-x86_64-pc-windows-gnu rustc --profile $Profile --locked --bin clippi --manifest-path (Join-Path $projectRoot 'Cargo.toml') --target-dir $TargetDir --jobs 2 -- -C "linker=$linker"
    if ($LASTEXITCODE -ne 0) { throw "$Profile build failed" }
    $output = Join-Path $projectRoot 'dist-local'
    New-Item -ItemType Directory -Force -Path $output | Out-Null
    $executable = Join-Path $output 'Clippi.exe'
    $builtExecutable = Join-Path $TargetDir "$Profile\clippi.exe"
    Get-CimInstance Win32_Process -Filter "Name = 'Clippi.exe'" |
        Where-Object { $_.ExecutablePath -eq $executable } |
        ForEach-Object { Stop-Process -Id $_.ProcessId -Force -ErrorAction SilentlyContinue }
    for ($attempt = 0; $attempt -lt 5; $attempt++) {
        try {
            Copy-Item -LiteralPath $builtExecutable -Destination $executable -Force
            break
        } catch {
            if ($attempt -eq 4) { throw }
            Start-Sleep -Milliseconds 200
        }
    }
    if ((Get-FileHash -LiteralPath $builtExecutable).Hash -ne (Get-FileHash -LiteralPath $executable).Hash) {
        throw 'Copied executable does not match the build output.'
    }
    Get-Item -LiteralPath $executable | Select-Object FullName, Length
} finally {
    $env:Path = $savedPath
    $env:CARGO_HOME = $savedCargoHome
    $env:RUSTUP_HOME = $savedRustupHome
    $env:GPUI_FXC_PATH = $savedFxc
    $env:TEMP = $savedTemp
    $env:TMP = $savedTmp
}
