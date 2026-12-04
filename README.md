<p align="center">
  <img src="assets/icon.png" width="88" height="88" alt="Warmi logo">
</p>

<h1 align="center">Warmi</h1>

<p align="center">
  A simpler alternative to f.lux for Windows, built on WinUI 3<br>
</p>

<p align="center">
  <img src="assets/screenshot.png" width="760" alt="Warmi tray panel showing brightness and warmth controls for all displays">
</p>

## Install
### GitHub Releases

Download the build [GitHub Releases](https://github.com/aprogramq/warmi/releases).

### Cargo

```powershell
cargo install warmi
```

> you can only launch it from the terminal

### Build from source

Use the Rust MSVC toolchain (Rust 1.95 or newer), Visual Studio C++ Build Tools, and a Windows SDK.

From the repository root, run the following in PowerShell.

```powershell
cargo build --release
```

### Build the installer

From the repository root in PowerShell, use `-Architecture` to choose the target.

```powershell
.\installer\build.ps1 -Architecture x64/arm64
```

The script builds `Warmi-<version>-<architecture>-Setup.exe` to `target\installer`.

## Issues

If you run into any problems, please open an issue. I’d be happy to help!
