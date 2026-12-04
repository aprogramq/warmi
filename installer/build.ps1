param(
    [string] $CompilerPath,

    [ValidateSet('x64', 'arm64')]
    [string] $Architecture = 'x64'
)

$ErrorActionPreference = 'Stop'
$PSNativeCommandUseErrorActionPreference = $false

$projectRoot = Split-Path -Parent $PSScriptRoot
$toolsDir = Join-Path $projectRoot 'target\installer-tools'

$targetTriple = 'x86_64-pc-windows-msvc'
$vcComponent = 'Microsoft.VisualStudio.Component.VC.Tools.x86.x64'
if ($Architecture -eq 'arm64') {
    $targetTriple = 'aarch64-pc-windows-msvc'
    $vcComponent = 'Microsoft.VisualStudio.Component.VC.Tools.ARM64'
}

$hostTriple = 'x86_64-pc-windows-msvc'
$hostArchitecture = 'x64'
if ([System.Runtime.InteropServices.RuntimeInformation]::OSArchitecture -eq 'Arm64') {
    $hostTriple = 'aarch64-pc-windows-msvc'
    $hostArchitecture = 'arm64'
}

$minimumRust = [version]'1.95.0'
$cargoHome = $env:CARGO_HOME

if (-not $cargoHome) {
    $cargoHome = Join-Path $env:USERPROFILE '.cargo'
}

$innoVersion = '7.1.1'
$innoDir = Join-Path $toolsDir "inno-$innoVersion"
$cachedCompiler = Join-Path $innoDir 'ISCC.exe'
$innoReady = Join-Path $innoDir '.ready'

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$sdkComponent = 'Microsoft.VisualStudio.Component.Windows11SDK.26100'

function Save-Bootstrapper($Uri, $Destination) {
    $ProgressPreference = 'SilentlyContinue'

    Invoke-WebRequest -Uri $Uri -OutFile $Destination -UseBasicParsing -TimeoutSec 120
}

function Test-NativeTools {
    $hasLinker = $false

    if ($env:VCToolsInstallDir) {
        $linkerPath = Join-Path $env:VCToolsInstallDir "bin\Host*\$Architecture\link.exe"
        $hasLinker = Test-Path -Path $linkerPath
    }

    if (-not $hasLinker -and (Test-Path -LiteralPath $vswhere -PathType Leaf)) {
        $installations = & $vswhere -products '*' -requires $vcComponent -property installationPath

        foreach ($installation in $installations) {
            $linkerPath = Join-Path $installation "VC\Tools\MSVC\*\bin\Host*\$Architecture\link.exe"

            if (Test-Path -Path $linkerPath) {
                $hasLinker = $true
                break
            }
        }
    }

    if (-not $hasLinker) {
        return $false
    }

    $sdkRegistryPaths = @(
        'HKLM:\SOFTWARE\Microsoft\Windows Kits\Installed Roots'
        'HKLM:\SOFTWARE\WOW6432Node\Microsoft\Windows Kits\Installed Roots'
    )
    $sdkRoots = Get-ItemPropertyValue -Path $sdkRegistryPaths -Name KitsRoot10 -ErrorAction SilentlyContinue

    foreach ($sdkRoot in $sdkRoots) {
        $resourceCompiler = Join-Path $sdkRoot "bin\10.*\$hostArchitecture\rc.exe"
        $kernelLibrary = Join-Path $sdkRoot "Lib\10.*\um\$Architecture\kernel32.lib"
        $ucrtLibrary = Join-Path $sdkRoot "Lib\10.*\ucrt\$Architecture\ucrt.lib"

        if (
            (Test-Path -Path $resourceCompiler) -and
            (Test-Path -Path $kernelLibrary) -and
            (Test-Path -Path $ucrtLibrary)
        ) {
            return $true
        }
    }

    return $false
}

function Install-NativeTools {
    Write-Host 'Installing Visual Studio C++ Build Tools and the Windows SDK. Windows may ask for administrator approval.'

    $bootstrapper = Join-Path $toolsDir "vs-buildtools-$([guid]::NewGuid()).exe"

    try {
        Save-Bootstrapper 'https://aka.ms/vs/17/release/vs_buildtools.exe' $bootstrapper

        $signature = Get-AuthenticodeSignature -LiteralPath $bootstrapper

        if (
            $signature.Status -ne 'Valid' -or
            $signature.SignerCertificate.Subject -notmatch '(^|,\s*)CN=Microsoft Corporation(,|$)'
        ) {
            throw 'The Visual Studio Build Tools bootstrapper does not have a valid Microsoft signature.'
        }

        $setupArgs = @(
            '--quiet'
            '--wait'
            '--norestart'
            '--add Microsoft.VisualStudio.Workload.VCTools'
            "--add $vcComponent"
            "--add $sdkComponent"
        )

        if (Test-Path -LiteralPath $vswhere -PathType Leaf) {
            $vswhereArgs = @(
                '-latest'
                '-products', 'Microsoft.VisualStudio.Product.BuildTools'
                '-version', '[17.0,18.0)'
                '-property', 'installationPath'
            )
            $existing = & $vswhere @vswhereArgs

            if ($existing) {
                $setupArgs = @(
                    'modify'
                    "--installPath `"$existing`""
                    '--channelId VisualStudio.17.Release'
                ) + $setupArgs
            }
        }

        $processOptions = @{
            FilePath = $bootstrapper
            ArgumentList = $setupArgs
            Verb = 'RunAs'
            WindowStyle = 'Hidden'
            Wait = $true
            PassThru = $true
        }
        $setup = Start-Process @processOptions

        if ($setup.ExitCode -notin @(0, 3010)) {
            throw "Visual Studio Build Tools setup failed (exit code $($setup.ExitCode))."
        }

        if (-not (Test-NativeTools)) {
            if ($setup.ExitCode -eq 3010) {
                throw 'Restart Windows to finish installing Visual Studio Build Tools, then run this script again.'
            }

            throw "The MSVC $Architecture linker or Windows SDK is still unavailable after setup."
        }
    }
    finally {
        Remove-Item -LiteralPath $bootstrapper -Force -ErrorAction SilentlyContinue
    }
}

function Find-RustCommand($Name) {
    $command = Get-Command $Name -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1

    if ($command) {
        return $command.Source
    }

    $path = Join-Path $cargoHome "bin\$Name"

    if (Test-Path -LiteralPath $path -PathType Leaf) {
        return $path
    }
}

function Test-RustToolchain($Cargo, $Rustc) {
    if (-not $Cargo -or -not $Rustc) {
        return $false
    }

    # Windows PowerShell can turn redirected native stderr into a terminating error.
    $ErrorActionPreference = 'Continue'
    $rustInfo = & $Rustc --version --verbose 2>$null
    if ($LASTEXITCODE -ne 0 -or $rustInfo -notcontains "host: $hostTriple") {
        return $false
    }

    if ($rustInfo[0] -notmatch '^rustc (\d+\.\d+\.\d+)') {
        return $false
    }

    $rustcVersion = [version]$Matches[1]

    if ($rustcVersion -lt $minimumRust) {
        return $false
    }

    $libDir = & $Rustc --print target-libdir --target $targetTriple 2>$null

    if ($LASTEXITCODE -ne 0 -or -not $libDir) {
        return $false
    }

    $stdLibrary = Join-Path $libDir 'libstd-*.rlib'
    return (Test-Path -Path $stdLibrary)
}

function Test-RustupToolchain($Rustup, $Toolchain) {
    $ErrorActionPreference = 'Continue'
    $cargo = & $Rustup which --toolchain $Toolchain cargo 2>$null
    $rustc = & $Rustup which --toolchain $Toolchain rustc 2>$null

    return (Test-RustToolchain $cargo $rustc)
}

function Install-Rustup {
    Write-Host 'Installing Rust and Cargo for the current user.'

    $uri = "https://static.rust-lang.org/rustup/dist/$hostTriple/rustup-init.exe"
    $bootstrapper = Join-Path $toolsDir "rustup-init-$([guid]::NewGuid()).exe"

    try {
        $checksum = Invoke-RestMethod -Uri "$uri.sha256" -UseBasicParsing -TimeoutSec 60
        $expectedHash = ($checksum -split '\s+')[0]
        Save-Bootstrapper $uri $bootstrapper

        $actualHash = (Get-FileHash -LiteralPath $bootstrapper -Algorithm SHA256).Hash

        if ($actualHash -ne $expectedHash) {
            throw 'The Rustup bootstrapper failed its SHA-256 check.'
        }

        & $bootstrapper -y --default-host $hostTriple --default-toolchain none --no-modify-path | Out-Host

        if ($LASTEXITCODE -ne 0) {
            throw "Rustup setup failed (exit code $LASTEXITCODE)."
        }
    }
    finally {
        Remove-Item -LiteralPath $bootstrapper -Force -ErrorAction SilentlyContinue
    }
}

function Get-CargoCommand {
    $cargo = Find-RustCommand 'cargo.exe'
    $rustc = Find-RustCommand 'rustc.exe'

    if (Test-RustToolchain $cargo $rustc) {
        return @{
            Executable = $cargo
            Prefix = @()
        }
    }

    $rustup = Find-RustCommand 'rustup.exe'

    if (-not $rustup) {
        Install-Rustup
        $rustup = Find-RustCommand 'rustup.exe'
    }

    if (-not $rustup) {
        throw 'Rustup is unavailable after setup.'
    }

    $toolchain = "stable-$hostTriple"

    if (-not (Test-RustupToolchain $rustup $toolchain)) {
        & $rustup toolchain install $toolchain --profile minimal --no-self-update --target $targetTriple | Out-Host

        if ($LASTEXITCODE -ne 0) {
            throw "Could not install the Rust toolchain '$toolchain' (exit code $LASTEXITCODE)."
        }
    }

    return @{
        Executable = $rustup
        Prefix = @('run', $toolchain, 'cargo')
    }
}

function Find-InnoCompiler {
    if (
        (Test-Path -LiteralPath $innoReady -PathType Leaf) -and
        (Test-Path -LiteralPath $cachedCompiler -PathType Leaf)
    ) {
        return $cachedCompiler
    }

    $command = Get-Command ISCC.exe -CommandType Application -ErrorAction SilentlyContinue |
        Select-Object -First 1

    if ($command) {
        return $command.Source
    }

    $directories = @($env:ProgramFiles, ${env:ProgramFiles(x86)}, "$env:LOCALAPPDATA\Programs")
    $paths = foreach ($directory in $directories) {
        Join-Path $directory 'Inno Setup 7\ISCC.exe'
        Join-Path $directory 'Inno Setup 6\ISCC.exe'
    }

    $paths |
        Where-Object { Test-Path -LiteralPath $_ -PathType Leaf } |
        Select-Object -First 1
}

function Install-InnoCompiler {
    Write-Host "Downloading Inno Setup $innoVersion."

    $release = 'is-' + $innoVersion.Replace('.', '_')
    $uri = "https://github.com/jrsoftware/issrc/releases/download/$release/innosetup-$innoVersion-x64.exe"
    $bootstrapper = Join-Path $toolsDir "inno-setup-$([guid]::NewGuid()).exe"

    try {
        Save-Bootstrapper $uri $bootstrapper

        $expectedHash = '8a5a6711c3766a6e5fb74f280ba0e3551e719ce94538d901fdbd1f8f9920b3f0'
        $actualHash = (Get-FileHash -LiteralPath $bootstrapper -Algorithm SHA256).Hash

        if ($actualHash -ne $expectedHash) {
            throw 'The Inno Setup bootstrapper failed its SHA-256 check.'
        }

        $setupArgs = "/PORTABLE=1 /CURRENTUSER /VERYSILENT /SUPPRESSMSGBOXES /NORESTART /DIR=`"$innoDir`""
        $setup = Start-Process -FilePath $bootstrapper -ArgumentList $setupArgs -WindowStyle Hidden -Wait -PassThru

        if ($setup.ExitCode -ne 0 -or -not (Test-Path -LiteralPath $cachedCompiler -PathType Leaf)) {
            throw "Could not set up the portable Inno Setup compiler (exit code $($setup.ExitCode))."
        }

        New-Item -Path $innoReady -ItemType File -Force | Out-Null
    }
    finally {
        Remove-Item -LiteralPath $bootstrapper -Force -ErrorAction SilentlyContinue
    }
}

if ($CompilerPath) {
    if (-not (Test-Path -LiteralPath $CompilerPath -PathType Leaf)) {
        throw "Inno Setup compiler not found at '$CompilerPath'."
    }

    $CompilerPath = (Resolve-Path -LiteralPath $CompilerPath).Path
}

New-Item -Path $toolsDir -ItemType Directory -Force | Out-Null
$lockPath = Join-Path $toolsDir 'build.lock'
$buildLock = $null

Push-Location -LiteralPath $projectRoot

try {
    try {
        $buildLock = [IO.File]::Open($lockPath, 'OpenOrCreate', 'ReadWrite', 'None')
    }
    catch [IO.IOException] {
        throw "Could not lock installer build at '$lockPath'. $($_.Exception.Message)"
    }

    if (-not (Test-NativeTools)) {
        Install-NativeTools
    }

    $cargoCommand = Get-CargoCommand
    $cargo = $cargoCommand.Executable
    $cargoPrefix = $cargoCommand.Prefix

    if (-not $CompilerPath) {
        $CompilerPath = Find-InnoCompiler

        if (-not $CompilerPath) {
            Install-InnoCompiler
            $CompilerPath = $cachedCompiler
        }
    }

    $metadataJson = & $cargo @cargoPrefix metadata --format-version 1 --no-deps --locked

    if ($LASTEXITCODE -ne 0) {
        throw 'Could not read the Cargo package metadata.'
    }

    $metadata = $metadataJson | ConvertFrom-Json
    $version = $metadata.packages[0].version
    $executable = Join-Path $metadata.target_directory "$targetTriple\release\warmi.exe"
    $outputDir = Join-Path $metadata.target_directory 'installer'

    & $cargo @cargoPrefix rustc --release --locked --target $targetTriple -- -C target-feature=+crt-static

    if ($LASTEXITCODE -ne 0) {
        throw 'The Warmi release build failed.'
    }

    if (-not (Test-Path -LiteralPath $executable -PathType Leaf)) {
        throw "The Warmi build did not produce '$executable'."
    }

    New-Item -Path $outputDir -ItemType Directory -Force | Out-Null

    $compilerArgs = @(
        "/DWarmiVersion=$version"
        "/DWarmiExe=$executable"
        "/DWarmiArchitecture=$Architecture"
        "/O$outputDir"
        (Join-Path $PSScriptRoot 'warmi.iss')
    )

    & $CompilerPath @compilerArgs

    if ($LASTEXITCODE -ne 0) {
        throw 'Inno Setup could not build the installer.'
    }

    $installer = Join-Path $outputDir "warmi-$version-$Architecture-setup.exe"

    if (-not (Test-Path -LiteralPath $installer -PathType Leaf)) {
        throw "Inno Setup did not produce '$installer'."
    }

    Write-Host "Installer built at $installer"
}
finally {
    if ($buildLock) {
        $buildLock.Dispose()
    }

    Pop-Location
}
