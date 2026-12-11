#if Ver < EncodeVer(6, 4, 0)
  #error Inno Setup 6.4 or newer is required
#endif
#define Product "lampodesk"
#define ServiceName "lampodesk"
#define Agent "lampodesk-agent.exe"

[Setup]
AppId={#Product}.windows
AppName={#Product}
AppVersion={#AppVersion}
AppPublisher=lampodesk
VersionInfoVersion={#NumericVersion}
VersionInfoTextVersion={#AppVersion}
VersionInfoProductTextVersion={#AppVersion}
SetupIconFile={#AppIcon}
UninstallDisplayIcon={app}\lampodesk.exe
DefaultDirName={autopf64}\{#Product}
UsePreviousAppDir=no
DisableDirPage=yes
DisableProgramGroupPage=yes
DisableWelcomePage=no
PrivilegesRequired=admin
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
MinVersion=10.0
Compression=lzma2
SolidCompression=yes
SetupMutex=Global\{#Product}.setup
CloseApplications=yes
CloseApplicationsFilter=lampodesk.exe,lampodesk-viewer.exe
RestartApplications=no
WizardStyle=modern
OutputBaseFilename=lampodesk-{#AppVersion}-windows-x64-setup

[Languages]
Name: "korean"; MessagesFile: "compiler:Languages\Korean.isl"
Name: "english"; MessagesFile: "compiler:Default.isl"

[CustomMessages]
korean.ServiceNotice=이 PC에 lampodesk 원격 접속 서비스를 설치합니다. 서비스는 Windows 시작 시 자동 실행되며, 접속을 허용한 뷰어는 로그인 화면과 관리자 권한 창을 조작할 수 있습니다.%n%n업데이트할 때 진행 중인 접속은 끊기며 이 PC의 ID와 설정은 보존됩니다.
english.ServiceNotice=Install the lampodesk remote access service on this PC. It starts with Windows. Authorized viewers can control the sign-in screen and administrator windows.%n%nUpdates disconnect active sessions and keep this PC's ID and settings.
korean.RunApp=lampodesk 열기
english.RunApp=Open lampodesk
korean.WrongPath=설치 경로 또는 기존 서비스 경로가 올바르지 않습니다.
english.WrongPath=The installation path or existing service path is unexpected.
korean.StopFailed=기존 서비스를 중지하거나 파일을 백업하지 못했습니다. 설치를 중단합니다.
english.StopFailed=Could not stop the service or back up the existing files. Setup will exit.
korean.StartFailed=새 서비스의 시작과 버전을 확인하지 못했습니다. 설치를 취소합니다.
english.StartFailed=Could not verify the new service and its version. Canceling installation.
korean.RecoveryFailed=이전 버전 복구에 실패했습니다. 설치 파일을 다시 실행하세요.
english.RecoveryFailed=Recovery failed. Run the installer again.
korean.Purge=이 PC의 서비스 ID와 설정, 접속 기록도 영구 삭제하시겠습니까?%n%n아니요를 선택하면 보호된 폴더에 보관하고 재설치할 때 다시 사용합니다.
english.Purge=Permanently delete this PC's service identity, settings and connection history too?%n%nChoose No to keep them in a protected folder for reinstallation.
korean.RemoveFailed=서비스 또는 설정 정리가 완료되지 않았습니다. 다시 제거해 주세요.
english.RemoveFailed=Could not finish removing the service or settings. Retry uninstallation.

[Files]
Source: "{#BinDir}\lampodesk.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\lampodesk-viewer.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#BinDir}\{#Agent}"; DestDir: "{app}"; Flags: ignoreversion; AfterInstall: ActivateService

[Icons]
Name: "{commonprograms}\{#Product}"; Filename: "{app}\lampodesk.exe"; WorkingDir: "{app}"

[Run]
Filename: "{app}\lampodesk.exe"; Description: "{cm:RunApp}"; Flags: nowait postinstall skipifsilent runasoriginaluser

[Code]
const
  ServiceKey = 'SYSTEM\CurrentControlSet\Services\{#ServiceName}';
var
  HadService, StartedMaintenance, Committed, TriedActivation: Boolean;

function AgentPath: String;
begin
  Result := ExpandConstant('{app}\{#Agent}');
end;

function MaintenanceAgent: String;
begin
  Result := ExpandConstant('{tmp}\{#Agent}');
end;

function ExpectedPaths: Boolean;
var
  Image: String;
begin
  Result := CompareText(ExpandConstant('{app}'), ExpandConstant('{autopf64}\{#Product}')) = 0;
  if Result and RegKeyExists(HKLM64, ServiceKey) then
    Result := RegQueryStringValue(HKLM64, ServiceKey, 'ImagePath', Image) and
      (CompareText(Image, '"' + AgentPath + '" service run') = 0);
end;

function ServiceAction(const ProgramPath, Action: String): Boolean;
var
  ExitCode: Integer;
begin
  Result := Exec(ProgramPath, 'service package ' + Action, ExtractFileDir(ProgramPath),
    SW_HIDE, ewWaitUntilTerminated, ExitCode) and (ExitCode = 0);
  Log(Format('Service %s returned %d', [Action, ExitCode]));
end;

procedure InitializeWizard;
begin
  WizardForm.WelcomeLabel2.Caption := CustomMessage('ServiceNotice');
end;

function BackupFile(const Name: String): Boolean;
var
  Current: String;
begin
  Current := ExpandConstant('{app}\') + Name;
  Result := not FileExists(Current) or FileCopy(Current, ExpandConstant('{tmp}\old-') + Name, True);
end;

procedure CurStepChanged(Step: TSetupStep);
begin
  if Step = ssInstall then begin
    if not ExpectedPaths then begin
      SuppressibleMsgBox(CustomMessage('WrongPath'), mbError, MB_OK, IDOK);
      Abort;
    end;
    ExtractTemporaryFile('{#Agent}');
    HadService := RegKeyExists(HKLM64, ServiceKey);
    if not (BackupFile('lampodesk.exe') and BackupFile('lampodesk-viewer.exe') and BackupFile('{#Agent}')) then begin
      SuppressibleMsgBox(CustomMessage('StopFailed'), mbError, MB_OK, IDOK);
      Abort;
    end;
    StartedMaintenance := True;
    if not ServiceAction(MaintenanceAgent, 'prepare') then begin
      SuppressibleMsgBox(CustomMessage('StopFailed'), mbError, MB_OK, IDOK);
      Abort;
    end;
  end else if Step = ssPostInstall then
    Committed := True;
end;

procedure ActivateService;
begin
  if (GetSHA256OfFile(AgentPath) <> '{#GetSHA256OfFile(BinDir + "\lampodesk-agent.exe")}') or
     (GetSHA256OfFile(ExpandConstant('{app}\lampodesk.exe')) <> '{#GetSHA256OfFile(BinDir + "\lampodesk.exe")}') or
     (GetSHA256OfFile(ExpandConstant('{app}\lampodesk-viewer.exe')) <> '{#GetSHA256OfFile(BinDir + "\lampodesk-viewer.exe")}') then
    RaiseException(CustomMessage('StartFailed'));
  TriedActivation := True;
  if not ServiceAction(AgentPath, 'activate') then begin
    if HadService then
      ServiceAction(MaintenanceAgent, 'prepare')
    else
      ServiceAction(MaintenanceAgent, 'remove');
    RaiseException(CustomMessage('StartFailed'));
  end;
end;

function RestoreFile(const Name: String): Boolean;
var
  Saved: String;
begin
  Saved := ExpandConstant('{tmp}\old-') + Name;
  Result := not FileExists(Saved) or FileCopy(Saved, ExpandConstant('{app}\') + Name, False);
end;

procedure DeinitializeSetup;
var
  Recovered: Boolean;
begin
  if StartedMaintenance and not Committed then begin
    if TriedActivation then begin
      if HadService then ServiceAction(MaintenanceAgent, 'prepare')
      else if RegKeyExists(HKLM64, ServiceKey) then ServiceAction(MaintenanceAgent, 'remove');
    end;
    Recovered := RestoreFile('lampodesk.exe') and RestoreFile('lampodesk-viewer.exe') and RestoreFile('{#Agent}');
    if HadService and Recovered then Recovered := ServiceAction(MaintenanceAgent, 'resume');
    if not Recovered then SuppressibleMsgBox(CustomMessage('RecoveryFailed'), mbError, MB_OK, IDOK);
  end;
end;

procedure CurUninstallStepChanged(Step: TUninstallStep);
var
  Action: String;
begin
  if Step <> usUninstall then Exit;
  if not ExpectedPaths then begin
    SuppressibleMsgBox(CustomMessage('WrongPath'), mbError, MB_OK, IDOK);
    Abort;
  end;
  Action := 'remove';
  if not UninstallSilent then
    if MsgBox(CustomMessage('Purge'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      Action := 'purge';
  if not ServiceAction(AgentPath, Action) then begin
    SuppressibleMsgBox(CustomMessage('RemoveFailed'), mbError, MB_OK, IDOK);
    Abort;
  end;
end;
