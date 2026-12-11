#if (Ver < EncodeVer(6, 4, 0)) || (Ver >= EncodeVer(7, 0, 0))
  #error Inno Setup 6.4 through 6.x is required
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
UninstallDisplayName={#Product}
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
ExtraDiskSpaceRequired=104857600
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
korean.ServiceNotice=이 PC에 lampodesk 서비스를 설치하고 시작합니다. 새 프로필은 ‘원격 접속 받기’가 켜진 상태로 시작합니다. 인증된 뷰어는 로그인 화면과 관리자 권한 창을 조작할 수 있습니다. 홈에서 원격 접속 받기를 끌 수 있습니다.%n%nWindows 자동 시작은 첫 실행 때 선택합니다. 업데이트하면 진행 중인 접속이 끊기며 이 PC의 ID와 설정은 유지됩니다.
english.ServiceNotice=Setup installs and starts the lampodesk service. New profiles accept connections by default. Authorized viewers can control the sign-in screen and administrator windows. You can turn off incoming connections on Home.%n%nChoose whether to start with Windows on first launch. Updates disconnect active sessions and keep this PC's ID and settings.
korean.RunApp=lampodesk 열기
english.RunApp=Open lampodesk
korean.WrongPath=설치 경로 또는 기존 서비스 경로가 올바르지 않습니다.
english.WrongPath=The installation path or existing service path is unexpected.
korean.StopFailed=기존 서비스를 중지하거나 파일을 백업하지 못했습니다. 설치를 중단합니다.
english.StopFailed=Could not stop the service or back up the existing files. Setup will exit.
korean.CopyFailed=컨트롤러를 트레이에서 종료하고 뷰어를 닫은 뒤 다시 실행해 주세요.
english.CopyFailed=Exit the controller from the tray and close the viewer, then retry.
korean.StartFailed=새 서비스의 시작과 버전을 확인하지 못했습니다. 설치를 취소합니다.
english.StartFailed=Could not verify the new service and its version. Canceling installation.
korean.RecoveryFailed=이전 버전 복구에 실패했습니다. 설치 파일을 다시 실행하세요.
english.RecoveryFailed=Recovery failed. Run the installer again.
korean.Purge=이 PC의 서비스 ID와 설정, 접속 기록도 영구 삭제하시겠습니까?%n%n아니요를 선택하면 보호된 폴더에 보관하고 재설치할 때 다시 사용합니다.
english.Purge=Permanently delete this PC's service identity, settings and connection history too?%n%nChoose No to keep them in a protected folder for reinstallation.
korean.RemoveFailed=서비스 또는 설정 정리가 완료되지 않았습니다. 다시 제거해 주세요.
english.RemoveFailed=Could not finish removing the service or settings. Retry uninstallation.

[Files]
Source: "{#BinDir}\lampodesk.exe"; Flags: dontcopy
Source: "{#BinDir}\lampodesk-viewer.exe"; Flags: dontcopy
Source: "{#BinDir}\{#Agent}"; Flags: dontcopy

[UninstallDelete]
Type: files; Name: "{app}\lampodesk.exe"
Type: files; Name: "{app}\lampodesk-viewer.exe"
Type: files; Name: "{app}\{#Agent}"
Type: dirifempty; Name: "{app}"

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

procedure RegisterExtraCloseApplicationsResources;
begin
  RegisterExtraCloseApplicationsResource(True, ExpandConstant('{app}\lampodesk.exe'));
  RegisterExtraCloseApplicationsResource(True, ExpandConstant('{app}\lampodesk-viewer.exe'));
end;

function ProgramClosed(const Name: String): Boolean;
var
  Target: String;
  Probe: TFileStream;
begin
  Target := ExpandConstant('{app}\') + Name;
  Result := True;
  if FileExists(Target) then begin
    try
      Probe := TFileStream.Create(Target, fmOpenReadWrite or fmShareExclusive);
      Probe.Free;
    except
      Result := False;
    end;
  end;
end;

procedure RequireClosedPrograms;
begin
  while not (ProgramClosed('lampodesk.exe') and ProgramClosed('lampodesk-viewer.exe')) do
    if SuppressibleMsgBox(CustomMessage('CopyFailed'), mbError, MB_RETRYCANCEL, IDCANCEL) <> IDRETRY then Abort;
end;

procedure ReplaceProgram(const Name, Digest: String);
var
  Target: String;
begin
  Target := ExpandConstant('{app}\') + Name;
  if not FileCopy(ExpandConstant('{tmp}\') + Name, Target, False) then
    RaiseException(CustomMessage('CopyFailed') + #13#10 + Target);
  if CompareText(GetSHA256OfFile(Target), Digest) <> 0 then
    RaiseException(CustomMessage('StartFailed'));
end;

function RestoreFile(const Name: String): Boolean;
var
  Saved, Target: String;
begin
  Saved := ExpandConstant('{tmp}\old-') + Name;
  Target := ExpandConstant('{app}\') + Name;
  if FileExists(Saved) then
    Result := (FileExists(Target) and (GetSHA256OfFile(Target) = GetSHA256OfFile(Saved))) or FileCopy(Saved, Target, False)
  else
    Result := not FileExists(Target) or DeleteFile(Target);
end;

procedure Recover;
var
  Recovered: Boolean;
begin
  if StartedMaintenance and not Committed then begin
    StartedMaintenance := False;
    if TriedActivation then begin
      if HadService then ServiceAction(MaintenanceAgent, 'prepare')
      else if RegKeyExists(HKLM64, ServiceKey) then ServiceAction(MaintenanceAgent, 'remove');
    end;
    Recovered := RestoreFile('{#Agent}');
    if HadService and Recovered then Recovered := ServiceAction(MaintenanceAgent, 'resume');
    if not RestoreFile('lampodesk-viewer.exe') then Recovered := False;
    if not RestoreFile('lampodesk.exe') then Recovered := False;
    if not Recovered then SuppressibleMsgBox(CustomMessage('RecoveryFailed'), mbError, MB_OK, IDOK);
  end;
end;

procedure CurStepChanged(Step: TSetupStep);
var
  Reason: String;
begin
  if Step = ssInstall then begin
    if not ExpectedPaths then begin
      SuppressibleMsgBox(CustomMessage('WrongPath'), mbError, MB_OK, IDOK);
      Abort;
    end;
    RequireClosedPrograms;
    { Abort terminates Setup at ssInstall. AfterInstall only reports a callback exception. }
    try
      ExtractTemporaryFile('lampodesk.exe');
      ExtractTemporaryFile('lampodesk-viewer.exe');
      ExtractTemporaryFile('{#Agent}');
      HadService := RegKeyExists(HKLM64, ServiceKey);
      if not (ForceDirectories(ExpandConstant('{app}')) and BackupFile('lampodesk.exe') and
              BackupFile('lampodesk-viewer.exe') and BackupFile('{#Agent}')) then
        RaiseException(CustomMessage('StopFailed'));
      if not ServiceAction(MaintenanceAgent, 'prepare') then RaiseException(CustomMessage('StopFailed'));
      StartedMaintenance := True;
      ReplaceProgram('lampodesk.exe', '{#GetSHA256OfFile(BinDir + "\lampodesk.exe")}');
      ReplaceProgram('lampodesk-viewer.exe', '{#GetSHA256OfFile(BinDir + "\lampodesk-viewer.exe")}');
      ReplaceProgram('{#Agent}', '{#GetSHA256OfFile(BinDir + "\lampodesk-agent.exe")}');
      TriedActivation := True;
      if not ServiceAction(AgentPath, 'activate') then RaiseException(CustomMessage('StartFailed'));
    except
      Reason := GetExceptionMessage;
      Recover;
      SuppressibleMsgBox(Reason, mbError, MB_OK, IDOK);
      Abort;
    end;
  end else if Step = ssPostInstall then
    Committed := True;
end;

procedure DeinitializeSetup;
begin
  Recover;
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
  RequireClosedPrograms;
  Action := 'remove';
  if not UninstallSilent then
    if MsgBox(CustomMessage('Purge'), mbConfirmation, MB_YESNO or MB_DEFBUTTON2) = IDYES then
      Action := 'purge';
  if not ServiceAction(AgentPath, Action) then begin
    SuppressibleMsgBox(CustomMessage('RemoveFailed'), mbError, MB_OK, IDOK);
    Abort;
  end;
end;
