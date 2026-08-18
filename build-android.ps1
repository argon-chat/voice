<#
.SYNOPSIS
    Builds libargon_voice.so for Android and stages it under native/dist/<abi>/.

.DESCRIPTION
    Wraps cargo-ndk. Two ABIs are produced by default:

      arm64-v8a   (aarch64-linux-android) — every real device since ~2017
      x86_64      (x86_64-linux-android)  — the emulator

    armeabi-v7a is deliberately not built: the app's SupportedOSPlatformVersion is
    26.0 and 32-bit ARM would add ~20 MB of libwebrtc for a vanishing share of
    devices. Add "armeabi-v7a" to -Abi if that changes.

    The first run downloads a prebuilt libwebrtc (~400 MB compressed per ABI) from
    the livekit/rust-sdks GitHub releases and compiles the webrtc-sys cxx bridge.
    Budget 15-40 minutes for a cold build per ABI; incremental rebuilds of this
    crate alone take seconds.

.PARAMETER Abi
    Android ABIs to build. Default: arm64-v8a, x86_64.

.PARAMETER Configuration
    Debug or Release. Default: Release.

.PARAMETER ApiLevel
    Android API level to compile against. Must be >= the app's
    SupportedOSPlatformVersion (26). Default: 26.

.EXAMPLE
    ./build-android.ps1
    ./build-android.ps1 -Abi arm64-v8a -Configuration Debug
#>
[CmdletBinding()]
param(
    [ValidateSet('arm64-v8a', 'x86_64', 'armeabi-v7a', 'x86')]
    [string[]]$Abi = @('arm64-v8a', 'x86_64'),

    [ValidateSet('Debug', 'Release')]
    [string]$Configuration = 'Release',

    # Which TLS trust anchors the .so carries.
    #
    #   webpki - bundles the Mozilla root set. The default, because the device store
    #            path does not work: on an API 36 image, connecting to a public host
    #            fails with "no native root CA certificates found" — the roots have
    #            moved into the Conscrypt APEX, where rustls-native-certs cannot see
    #            them.
    #   native - reads the device store. Only for an SFU behind a private CA, and
    #            then only on an image where that store is still readable.
    [ValidateSet('webpki', 'native')]
    [string]$TlsRoots = 'webpki',

    [int]$ApiLevel = 26
)

$ErrorActionPreference = 'Stop'
$root = $PSScriptRoot

function Assert-Tool([string]$Name, [string]$Probe, [string]$Hint) {
    if (-not (Get-Command $Probe -ErrorAction SilentlyContinue)) {
        throw "$Name not found on PATH. $Hint"
    }
}

# --- preflight -------------------------------------------------------------

Assert-Tool 'cargo' 'cargo' 'Install Rust from https://rustup.rs.'

if (-not (cargo ndk --version 2>$null)) {
    throw 'cargo-ndk not found. Install it with:  cargo install cargo-ndk'
}

$ndk = $env:ANDROID_NDK_HOME
if (-not $ndk) { $ndk = $env:ANDROID_NDK_ROOT }
if (-not $ndk -or -not (Test-Path $ndk)) {
    throw @'
Android NDK not found.

Set ANDROID_NDK_HOME to an NDK r25+ install. webrtc-sys also probes
%LOCALAPPDATA%\Android\sdk\ndk\<version> on Windows, but this project's SDK lives
in "C:\Program Files (x86)\Android\android-sdk", so the variable is required.

Install with the SDK manager, e.g.
  & "$env:ANDROID_HOME\cmdline-tools\latest\bin\sdkmanager.bat" "ndk;27.2.12479018"
then
  $env:ANDROID_NDK_HOME = "$env:ANDROID_HOME\ndk\27.2.12479018"
'@
}

Write-Host "NDK:            $ndk"
Write-Host "Configuration:  $Configuration"
Write-Host "ABIs:           $($Abi -join ', ')"
Write-Host "API level:      $ApiLevel"

# Rust targets must be installed once per toolchain.
$targets = @{
    'arm64-v8a'   = 'aarch64-linux-android'
    'x86_64'      = 'x86_64-linux-android'
    'armeabi-v7a' = 'armv7-linux-androideabi'
    'x86'         = 'i686-linux-android'
}

$installed = (rustup target list --installed) -split "`r?`n"
foreach ($a in $Abi) {
    $triple = $targets[$a]
    if ($installed -notcontains $triple) {
        Write-Host "Installing Rust target $triple ..."
        rustup target add $triple
        if ($LASTEXITCODE -ne 0) { throw "rustup target add $triple failed" }
    }
}

# --- build -----------------------------------------------------------------

$dist = Join-Path $root 'dist'
New-Item -ItemType Directory -Force $dist | Out-Null

$abiArgs = @()
foreach ($a in $Abi) { $abiArgs += @('-t', $a) }

$cargoArgs = @('ndk') + $abiArgs + @(
    '--platform', $ApiLevel,
    '-o', $dist,
    'build',
    '-p', 'argon-voice'
)
if ($Configuration -eq 'Release') { $cargoArgs += '--release' }

$cargoArgs += @('--no-default-features', '--features', "tls-$TlsRoots-roots")

Push-Location $root
try {
    Write-Host "cargo $($cargoArgs -join ' ')"
    & cargo @cargoArgs
    if ($LASTEXITCODE -ne 0) { throw "cargo ndk failed with exit code $LASTEXITCODE" }
}
finally {
    Pop-Location
}

# --- report ----------------------------------------------------------------

Write-Host ''
Write-Host 'Staged libraries:'
Get-ChildItem $dist -Recurse -Filter 'libargon_voice.so' | ForEach-Object {
    $mb = [math]::Round($_.Length / 1MB, 1)
    Write-Host ("  {0,-14} {1,8} MB  {2}" -f $_.Directory.Name, $mb, $_.FullName)
}

# libwebrtc's Android ADM is half Java. Without this jar in the APK the audio
# device module cannot be constructed and connect() produces silence.
$jar = Get-ChildItem (Join-Path $root 'target') -Recurse -Filter 'libwebrtc.jar' -ErrorAction SilentlyContinue |
    Select-Object -First 1
if ($jar) {
    Copy-Item $jar.FullName (Join-Path $dist 'libwebrtc.jar') -Force
    Write-Host ("  libwebrtc.jar  {0,8} MB  {1}" -f [math]::Round($jar.Length / 1MB, 1), (Join-Path $dist 'libwebrtc.jar'))
}
else {
    Write-Warning 'libwebrtc.jar was not found under target/. See README "Android-side work this does not do for you".'
}

Write-Host ''
Write-Host 'Next: reference these from the MAUI csproj — see native/README.md.'
