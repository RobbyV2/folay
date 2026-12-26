#ifndef MyAppVersion
  #error Pass the Cargo package version using /DMyAppVersion
#endif
#ifndef MyBinaryPath
  #define MyBinaryPath "..\..\target\release\folay.exe"
#endif
#ifndef MyOutputDir
  #define MyOutputDir "..\..\dist"
#endif

[Setup]
AppId={{8D6E7B42-3C7A-4F4A-9B14-6D527C9E4F12}
AppName=folay
AppVersion={#MyAppVersion}
AppPublisher=RobbyV2
AppPublisherURL=https://github.com/RobbyV2/folay
DefaultDirName={localappdata}\Programs\folay
DefaultGroupName=folay
DisableProgramGroupPage=yes
PrivilegesRequired=lowest
ArchitecturesAllowed=x64compatible
OutputDir={#MyOutputDir}
OutputBaseFilename=folay-{#MyAppVersion}-x86_64-windows-setup
Compression=lzma2
SolidCompression=yes
WizardStyle=modern
ChangesEnvironment=yes

[Files]
Source: "{#MyBinaryPath}"; DestDir: "{app}"; Flags: ignoreversion
Source: "..\..\LICENSE"; DestDir: "{app}"; Flags: ignoreversion

[Tasks]
Name: "addtopath"; Description: "Add folay to user PATH"; Flags: checkedonce

[Code]
const
  EnvKey = 'Environment';
  SetupKey = 'Software\folay\Installer';

procedure EnvAddPath(Path: string);
var
  Paths: string;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths) then
    Paths := '';
  if Pos(';' + Uppercase(Path) + ';', ';' + Uppercase(Paths) + ';') > 0 then
    Exit;
  if (Length(Paths) > 0) and (Paths[Length(Paths)] <> ';') then
    Paths := Paths + ';';
  Paths := Paths + Path;
  if RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths) then
    RegWriteStringValue(HKEY_CURRENT_USER, SetupKey, 'AddedPath', Path);
end;

procedure EnvRemovePath(Path: string);
var
  Paths: string;
  P: Integer;
begin
  if not RegQueryStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths) then
    Exit;
  P := Pos(';' + Uppercase(Path) + ';', ';' + Uppercase(Paths) + ';');
  if P = 0 then
    Exit;
  if P = 1 then
    Delete(Paths, 1, Length(Path) + 1)
  else
    Delete(Paths, P - 1, Length(Path) + 1);
  RegWriteExpandStringValue(HKEY_CURRENT_USER, EnvKey, 'Path', Paths);
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if (CurStep = ssPostInstall) and WizardIsTaskSelected('addtopath') then
    EnvAddPath(ExpandConstant('{app}'));
end;

procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Added: string;
begin
  if (CurUninstallStep = usPostUninstall) and
     RegQueryStringValue(HKEY_CURRENT_USER, SetupKey, 'AddedPath', Added) then
  begin
    EnvRemovePath(Added);
    RegDeleteValue(HKEY_CURRENT_USER, SetupKey, 'AddedPath');
    RegDeleteKeyIfEmpty(HKEY_CURRENT_USER, SetupKey);
  end;
end;
