#define MyAppName "CablePilot"
#define MyAppExeName "CablePilot.exe"
#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef AppChannel
  #define AppChannel "beta"
#endif
#ifndef SourceDir
  #define SourceDir "..\dist"
#endif
#ifndef OutputDir
  #define OutputDir "..\dist"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "CablePilot-windows-x64-installer"
#endif

[Setup]
; Per-user by design. A user who explicitly chooses another directory is still
; subject to that directory's ACLs; this package never requests elevation.
AppId={{7C6842D4-6B18-4C3A-BF63-85A85A776310}
AppName={#MyAppName}
AppVersion={#AppVersion}
AppVerName={#MyAppName} {#AppVersion} ({#AppChannel})
AppPublisher=CablePilot
VersionInfoVersion={#AppVersion}
VersionInfoCompany=CablePilot
VersionInfoProductName={#MyAppName}
DefaultDirName={localappdata}\Programs\CablePilot
DefaultGroupName={#MyAppName}
UsePreviousAppDir=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
SourceDir={#SourceDir}
Compression=lzma2/ultra64
SolidCompression=yes
WizardStyle=modern
DisableProgramGroupPage=yes
CloseApplications=yes
RestartApplications=no
SetupLogging=yes
UninstallDisplayName={#MyAppName}
UninstallDisplayIcon={app}\{#MyAppExeName}
CreateUninstallRegKey=yes
; package-windows.ps1 signs this setup executable after compilation. The
; uninstaller is not given signing secrets by the Inno compiler.
SignedUninstaller=no

[Languages]
Name: "chinesesimplified"; MessagesFile: "compiler:Default.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: checkedonceunchecked

[Files]
Source: "{#SourceDir}\CablePilot.exe"; DestDir: "{app}"; Flags: ignoreversion restartreplace
Source: "{#SourceDir}\cablepilot-updater.exe"; DestDir: "{app}"; Flags: ignoreversion restartreplace
Source: "{#SourceDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\version.json"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\SHA256SUMS.txt"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\licenses\*"; DestDir: "{app}\licenses"; Flags: ignoreversion

[Icons]
Name: "{group}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"
Name: "{group}\Uninstall {#MyAppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#MyAppName}"; Filename: "{app}\{#MyAppExeName}"; Tasks: desktopicon

[Run]
Filename: "{app}\{#MyAppExeName}"; Description: "{cm:LaunchProgram,{#MyAppName}}"; Flags: nowait postinstall skipifsilent

; Deliberately no data-directory deletion, wildcard uninstall rules, or database
; migration commands. Business data lives at %LOCALAPPDATA%\CablePilot and is
; retained by install, upgrade and uninstall alike.
[UninstallDelete]
Type: files; Name: "{app}\licenses\*"

[Code]
function HasBackupConfirmation(): Boolean;
var
  CommandTail: String;
begin
  CommandTail := ' ' + LowerCase(GetCmdTail()) + ' ';
  Result := Pos(' /cablepilot_backup_confirmed=1 ', CommandTail) > 0;
end;

function HasUserData(): Boolean;
var
  DataDirectory: String;
  CustomDataDirectory: String;
begin
  DataDirectory := ExpandConstant('{localappdata}\CablePilot');
  CustomDataDirectory := ExpandConstant('{env:CABLEPILOT_DATA_DIR}');
  Result := FileExists(DataDirectory + '\setup.json') or
    FileExists(DataDirectory + '\data\cablepilot.db');
  if CustomDataDirectory <> '' then
  begin
    Result := Result or FileExists(CustomDataDirectory + '\setup.json') or
      FileExists(CustomDataDirectory + '\data\cablepilot.db');
  end;
end;

function InitializeSetup(): Boolean;
begin
  Result := True;
  if HasUserData() then
  begin
    if WizardSilent() then
    begin
      if not HasBackupConfirmation() then
      begin
        Log('SAFE UPDATE ABORT: local user data exists and the caller did not confirm a consistent backup.');
        Result := False;
        Exit;
      end;
    end
    else
    begin
      if MsgBox('升级前请先在 CablePilot 中完成一致备份，并确认数据库迁移方案。' + #13#10 +
                '安装程序不会修改、迁移或删除 %LOCALAPPDATA%\CablePilot 下的用户数据。' + #13#10 +
                '是否已完成备份并继续升级？', mbInformation, MB_OKCANCEL) <> IDOK then
      begin
        Log('SAFE UPDATE ABORT: the user cancelled the pre-upgrade backup confirmation.');
        Result := False;
        Exit;
      end;
    end;
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    Log('PROGRAM INSTALL COMPLETE. Database migrations remain an application responsibility and require an existing restore point.');
  end;
end;
