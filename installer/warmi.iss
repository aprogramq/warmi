#ifndef WarmiArchitecture
  #define WarmiArchitecture "x64"
#endif

#if WarmiArchitecture == "arm64"
  #define WarmiWindowsArchitecture "arm64"
  #define WarmiRuntimeArchitecture "$10"
  #define WarmiRuntimeSha256 "a29130adb909c4ca340a30bd184cd96e216797eddf8faa90e16da0be8f74bf00"
#else
  #define WarmiWindowsArchitecture "x64os"
  #define WarmiRuntimeArchitecture "$04"
  #define WarmiRuntimeSha256 "ed1ac8aa9497473389a288017c7fc352c382ba8df6c08f36ddb5815bff283b2a"
#endif

[Setup]
AppId={{B9FD3258-6EA6-4534-B923-2B781C6DAC28}
AppName=Warmi
AppVersion={#WarmiVersion}
AppPublisher=aprogramq
AppMutex=Local\Warmi.Tray,Local\Brinight.Tray
DefaultDirName={localappdata}\Programs\Warmi
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed={#WarmiWindowsArchitecture}
ArchitecturesInstallIn64BitMode={#WarmiWindowsArchitecture}
MinVersion=10.0.22000
SetupIconFile=..\assets\icon.ico
UninstallDisplayIcon={app}\warmi.exe
OutputBaseFilename=warmi-{#WarmiVersion}-{#WarmiArchitecture}-setup
WizardStyle=modern

[Tasks]
Name: "autostart"; Description: "Launch Warmi on startup"

[Files]
Source: "{#WarmiExe}"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Warmi"; Filename: "{app}\warmi.exe"

[Registry]
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: string; ValueName: "Warmi"; ValueData: """{app}\warmi.exe"" --autostart"; Flags: uninsdeletevalue; Tasks: autostart
Root: HKCU; Subkey: "Software\Microsoft\Windows\CurrentVersion\Run"; ValueType: none; ValueName: "Warmi"; Flags: deletevalue; Tasks: not autostart

[Run]
Filename: "{app}\warmi.exe"; Description: "Launch Warmi"; Flags: nowait postinstall skipifsilent

[Code]
const
  RuntimeFamily = 'Microsoft.WindowsAppRuntime.2_8wekyb3d8bbwe';
  RuntimeMinimumVersion = $0002000400000000; { windows-reactor 0.100.0 requires 2.4.0.0 }
  RuntimeArchitectures = $01 or {#WarmiRuntimeArchitecture}; { neutral or target architecture }
  ProcessLifetime = 0;
  RuntimeInstaller = 'WindowsAppRuntimeInstall.exe';
  RuntimeUrl = 'https://aka.ms/windowsappsdk/2.7/2.7.0/windowsappruntimeinstall-{#WarmiArchitecture}.exe';
  RuntimeSha256 = '{#WarmiRuntimeSha256}';

var
  RuntimeDownloadPage: TDownloadWizardPage;

{ The Setup process is 32-bit even when installing a 64-bit application. }
function TryCreatePackageDependency(User: Cardinal; Family: String;
  MinVersion: Int64; Architectures, Lifetime: Integer; Artifact: Cardinal;
  Options: Integer; var DependencyId: Cardinal): Integer;
  external 'TryCreatePackageDependency@api-ms-win-appmodel-runtime-l1-1-5.dll stdcall';
procedure DeletePackageDependency(DependencyId: Cardinal);
  external 'DeletePackageDependency@api-ms-win-appmodel-runtime-l1-1-5.dll stdcall';
function GetProcessHeap: Cardinal;
  external 'GetProcessHeap@kernel32.dll stdcall';
function HeapFree(Heap: Cardinal; Flags: Cardinal; Memory: Cardinal): Integer;
  external 'HeapFree@kernel32.dll stdcall';

function HasWindowsAppRuntime: Boolean;
var
  DependencyId: Cardinal;
  Status: Integer;
begin
  DependencyId := 0;
  Status := TryCreatePackageDependency(0, RuntimeFamily, RuntimeMinimumVersion,
    RuntimeArchitectures, ProcessLifetime, 0, 0, DependencyId);
  Result := Status = 0;

  if Result then
  begin
    DeletePackageDependency(DependencyId);
    HeapFree(GetProcessHeap, 0, DependencyId);
  end
  else
  begin
    Log(Format('Windows App Runtime dependency check returned 0x%.8x.', [Status]));
  end;
end;

procedure InitializeWizard;
begin
  RuntimeDownloadPage := CreateDownloadPage('Windows App Runtime',
    'Downloading the runtime required to run Warmi.', nil);
  RuntimeDownloadPage.ShowBaseNameInsteadOfUrl := True;
end;

function PrepareToInstall(var NeedsRestart: Boolean): String;
var
  ExitCode: Integer;
begin
  Result := '';

  if HasWindowsAppRuntime then
  begin
    Log('A compatible Windows App Runtime is already installed.');
    Exit;
  end;

  RuntimeDownloadPage.Clear;
  RuntimeDownloadPage.Add(RuntimeUrl, RuntimeInstaller, RuntimeSha256);
  RuntimeDownloadPage.Show;
  try
    try
      RuntimeDownloadPage.Download;
    except
      Result := 'Could not download Windows App Runtime. ' + GetExceptionMessage;
      Exit;
    end;
  finally
    RuntimeDownloadPage.Hide;
  end;

  if not ShellExec('open', ExpandConstant('{tmp}\') + RuntimeInstaller, '--quiet',
    '', SW_HIDE, ewWaitUntilTerminated, ExitCode) then
  begin
    Result := 'Could not start the Windows App Runtime installer. ' + SysErrorMessage(ExitCode);
  end
  else if ExitCode <> 0 then
  begin
    Result := Format('Windows App Runtime installation failed (0x%.8x).', [ExitCode]);
  end
  else if not HasWindowsAppRuntime then
  begin
    Result := 'Windows App Runtime is unavailable for the current user after installation.';
  end;
end;

procedure CurStepChanged(CurrentStep: TSetupStep);
begin
  if CurrentStep = ssPostInstall then
  begin
    DeleteFile(ExpandConstant('{app}\brinight.exe'));
    DeleteFile(ExpandConstant('{autoprograms}\Brinight.lnk'));
    RegDeleteValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Brinight');
  end;
end;
