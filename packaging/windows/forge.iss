; Forge for Windows: per-user installer (no admin rights needed).
; Build: ISCC.exe /DAppVersion=3.0.0 /DSrc=<folder with forge.exe, forge-linux-x86_64, README.md, GUIDE.md, plugin\> forge.iss
; scripts/package.sh does this from WSL when Inno Setup is installed (winget install JRSoftware.InnoSetup --scope user).

#ifndef AppVersion
  #define AppVersion "3.0.0"
#endif
#ifndef Src
  #define Src "..\..\dist\stage-windows"
#endif
#ifndef OutDir
  #define OutDir "..\..\dist"
#endif

[Setup]
AppId={{8E3B6F2A-6C4D-4F7B-9E21-F0F6A1C4D5E7}
AppName=Forge
AppVersion={#AppVersion}
AppVerName=Forge {#AppVersion}
AppPublisher=Forge
AppComments=One window for every project: run, logs, databases, secrets, Claude Code.
DefaultDirName={localappdata}\Programs\Forge
DefaultGroupName=Forge
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutDir}
OutputBaseFilename=forge-{#AppVersion}-windows-x86_64-setup
SetupIconFile=..\forge.ico
UninstallDisplayIcon={app}\forge.ico
UninstallDisplayName=Forge
WizardStyle=modern
Compression=lzma2/max
SolidCompression=yes
ChangesEnvironment=yes
CloseApplications=force
RestartApplications=no

[Tasks]
Name: "desktopicon"; Description: "Create a desktop shortcut"; GroupDescription: "Shortcuts:"
Name: "addtopath"; Description: "Add the forge command to PATH (for terminals and Claude Code)"; GroupDescription: "Command line:"

[Files]
Source: "{#Src}\forge.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\forge-linux-x86_64"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\README.md"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#Src}\GUIDE.md"; DestDir: "{app}"; Flags: ignoreversion skipifsourcedoesntexist
Source: "{#Src}\plugin\*"; DestDir: "{app}\plugin"; Flags: ignoreversion recursesubdirs
Source: "..\forge.ico"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\Forge"; Filename: "{app}\forge.exe"; IconFilename: "{app}\forge.ico"; Comment: "One window for every project"
Name: "{autodesktop}\Forge"; Filename: "{app}\forge.exe"; IconFilename: "{app}\forge.ico"; Tasks: desktopicon

[Run]
Filename: "{app}\forge.exe"; Description: "Open Forge now"; Flags: nowait postinstall skipifsilent

[UninstallRun]
; Stop dev servers and the engine first, so no file is in use. Your data in %APPDATA%\Forge is kept.
Filename: "{app}\forge.exe"; Parameters: "shutdown"; Flags: runhidden waituntilterminated; RunOnceId: "ForgeShutdown"
; The engine needs a moment to exit and let go of forge.exe.
Filename: "{cmd}"; Parameters: "/c ping -n 4 127.0.0.1 >nul"; Flags: runhidden waituntilterminated; RunOnceId: "ForgeWait"

[UninstallDelete]
; Whatever is left in the program folder (files written after install). Data in %APPDATA%\Forge is kept.
Type: filesandordirs; Name: "{app}"

[Code]
const
  EnvKey = 'Environment';

function PathHas(Paths, Dir: string): Boolean;
begin
  Result := Pos(';' + Uppercase(Dir) + ';', ';' + Uppercase(Paths) + ';') > 0;
end;

procedure AddToPath(Dir: string);
var
  Paths: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths) then
    Paths := '';
  if PathHas(Paths, Dir) then
    exit;
  if (Paths <> '') and (Copy(Paths, Length(Paths), 1) <> ';') then
    Paths := Paths + ';';
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths + Dir);
end;

procedure RemoveFromPath(Dir: string);
var
  Paths: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths) then
    exit;
  Paths := ';' + Paths + ';';
  P := Pos(';' + Uppercase(Dir) + ';', Uppercase(Paths));
  if P = 0 then
    exit;
  Delete(Paths, P, Length(Dir) + 1);
  Paths := Copy(Paths, 2, Length(Paths) - 2);
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    AddToPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
begin
  if CurUninstallStep = usPostUninstall then
    RemoveFromPath(ExpandConstant('{app}'));
end;
