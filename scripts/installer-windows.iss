#ifndef AppVersion
  #define AppVersion "0.0.0"
#endif
#ifndef RepoRoot
  #define RepoRoot AddBackslash(SourcePath) + ".."
#endif
#ifndef SourceDir
  #define SourceDir RepoRoot + "\target\release"
#endif
#ifndef OutputDir
  #define OutputDir RepoRoot + "\dist"
#endif
#ifndef OutputBaseFilename
  #define OutputBaseFilename "sb-windows-x64-" + AppVersion + "-setup"
#endif

; Keep the tag for display, but use four unsigned 16-bit fields for Windows.
#define CoreVersion (LowerCase(Copy(AppVersion, 1, 1)) == "v" ? Copy(AppVersion, 2) : AppVersion)
#define Parts Copy(CoreVersion, 1, Min(Pos("-", CoreVersion + "-"), Pos("+", CoreVersion + "+")) - 1) + ".0.0.0.0"
#define NextPart(str *S) Str(Min(65535, Max(0, Int(DeleteToFirstPeriod(S), 0))))
#define NumericVersion NextPart(Parts) + "." + NextPart(Parts) + "." + NextPart(Parts) + "." + NextPart(Parts)

[Setup]
AppId={{8F6C2E4A-3B7D-4C19-9A5E-2D4B8E7F6A10}}
AppName=SchrodingerBox
AppVerName=SchrodingerBox {#AppVersion}
AppVersion={#NumericVersion}
VersionInfoVersion={#NumericVersion}
AppPublisher=SchrodingerBox
DefaultDirName={autopf}\SchrodingerBox
DefaultGroupName=SchrodingerBox
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
OutputDir={#OutputDir}
OutputBaseFilename={#OutputBaseFilename}
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
SetupIconFile={#RepoRoot}\crates\app\assets\sb.ico
UninstallDisplayIcon={app}\sb.exe
UninstallDisplayName=SchrodingerBox (SB)
CloseApplications=yes
RestartApplications=yes
DisableProgramGroupPage=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"

[InstallDelete]
Type: files; Name: "{app}\workbench.exe"
Type: files; Name: "{app}\workbench-cli.exe"
Type: files; Name: "{app}\workbench-relay.exe"

[Files]
Source: "{#SourceDir}\sb.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\sb-cli.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\sb-relay.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#SourceDir}\assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs createallsubdirs skipifsourcedoesntexist

[Icons]
Name: "{autoprograms}\SchrodingerBox"; Filename: "{app}\sb.exe"
Name: "{autodesktop}\SchrodingerBox"; Filename: "{app}\sb.exe"; Tasks: desktopicon

[Run]
Filename: "{app}\sb.exe"; Description: "{cm:LaunchProgram,SchrodingerBox}"; Flags: nowait postinstall skipifsilent
; The updater exits before files are replaced, so Restart Manager has no running app to relaunch.
Filename: "{app}\sb.exe"; Flags: nowait runasoriginaluser skipifnotsilent
