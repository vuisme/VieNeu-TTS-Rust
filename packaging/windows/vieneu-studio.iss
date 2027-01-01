#ifndef MyAppVersion
  #define MyAppVersion "0.2.9-beta.2"
#endif
#ifndef StageDir
  #define StageDir "..\..\dist\VieNeu-TTS-Rust-windows-x86_64"
#endif
#ifndef OutputDir
  #define OutputDir "..\..\release-assets"
#endif

[Setup]
AppId={{8D4F5E2A-9B31-4C7E-A6D1-2F8C91E4B703}
AppName=VieNeu TTS Rust
AppVersion={#MyAppVersion}
AppVerName=VieNeu TTS Rust {#MyAppVersion}
AppPublisher=VieNeu
AppPublisherURL=https://github.com/vuisme/VieNeu-TTS-Rust
AppSupportURL=https://github.com/vuisme/VieNeu-TTS-Rust/issues
DefaultDirName={autopf}\VieNeu TTS Rust
DefaultGroupName=VieNeu TTS Rust
DisableProgramGroupPage=yes
LicenseFile=..\..\LICENSE
OutputDir={#OutputDir}
OutputBaseFilename=VieNeu-TTS-Rust-Setup-x64
SetupIconFile=..\..\crates\vieneu-desktop\assets\icon.ico
UninstallDisplayIcon={app}\vieneu-studio.exe
Compression=lzma2/max
SolidCompression=yes
WizardStyle=modern
ArchitecturesAllowed=x64compatible
ArchitecturesInstallIn64BitMode=x64compatible
PrivilegesRequired=lowest
PrivilegesRequiredOverridesAllowed=dialog
CloseApplications=yes

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"

[Tasks]
Name: "desktopicon"; Description: "{cm:CreateDesktopIcon}"; GroupDescription: "{cm:AdditionalIcons}"; Flags: unchecked
Name: "cudaruntime"; Description: "Download NVIDIA CUDA GPU acceleration (~475 MB, compatible with CUDA 12 & 13 drivers)"; GroupDescription: "GPU Acceleration:"; Flags: unchecked; Check: HasNvidiaDriver

[Files]
Source: "{#StageDir}\vieneu-studio.exe"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\cudart64_12.dll"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\assets\*"; DestDir: "{app}\assets"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#StageDir}\runtime\*"; DestDir: "{app}\runtime"; Flags: ignoreversion recursesubdirs createallsubdirs
Source: "{#StageDir}\LICENSE"; DestDir: "{app}"; Flags: ignoreversion
Source: "{#StageDir}\README.md"; DestDir: "{app}"; Flags: ignoreversion

[Icons]
Name: "{autoprograms}\VieNeu TTS Rust"; Filename: "{app}\vieneu-studio.exe"; WorkingDir: "{app}"
Name: "{autodesktop}\VieNeu TTS Rust"; Filename: "{app}\vieneu-studio.exe"; WorkingDir: "{app}"; Tasks: desktopicon

[Run]
Filename: "{app}\vieneu-studio.exe"; Description: "{cm:LaunchProgram,VieNeu TTS Rust}"; Flags: nowait postinstall skipifsilent

[Code]
function HasNvidiaDriver(): Boolean;
begin
  Result := FileExists(ExpandConstant('{sys}\nvcuda.dll'));
end;

function IsWebView2Installed(): Boolean;
var
  Ver: String;
begin
  Result := False;
  if RegQueryStringValue(HKEY_LOCAL_MACHINE, 'SOFTWARE\WOW6432Node\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Ver) and (Ver <> '') and (Ver <> '0.0.0.0') then
    Result := True
  else if RegQueryStringValue(HKEY_LOCAL_MACHINE, 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Ver) and (Ver <> '') and (Ver <> '0.0.0.0') then
    Result := True
  else if RegQueryStringValue(HKEY_CURRENT_USER, 'SOFTWARE\Microsoft\EdgeUpdate\Clients\{F3017226-FE2A-4295-8BDF-00C3A9A7E4C5}', 'pv', Ver) and (Ver <> '') and (Ver <> '0.0.0.0') then
    Result := True;
end;

procedure InstallWebView2IfMissing();
var
  SetupPath: String;
  ResultCode: Integer;
begin
  if IsWebView2Installed() then
    Exit;
  try
    SetupPath := ExpandConstant('{tmp}\MicrosoftEdgeWebview2Setup.exe');
    DownloadTemporaryFile(
      'https://go.microsoft.com/fwlink/p/?LinkId=2124703',
      'MicrosoftEdgeWebview2Setup.exe',
      '',
      nil
    );
    if FileExists(SetupPath) then
      Exec(SetupPath, '/silent /install', '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
  except
    // Non-fatal: continue setup; user can install Edge WebView2 later if needed.
  end;
end;

procedure ExtractDllFromZip(ZipPath, InnerSuffix, DestPath: String);
var
  PsCmd: String;
  ResultCode: Integer;
begin
  PsCmd := '-NoProfile -ExecutionPolicy Bypass -Command "' +
    'Add-Type -AssemblyName System.IO.Compression.FileSystem; ' +
    '$z = [IO.Compression.ZipFile]::OpenRead(''' + ZipPath + '''); ' +
    'try { ' +
    '  $e = $z.Entries | Where-Object { $_.FullName -like ''*' + InnerSuffix + ''' } | Select-Object -First 1; ' +
    '  if ($e) { [IO.Compression.ZipFileExtensions]::ExtractToFile($e, ''' + DestPath + ''', $true) } ' +
    '} finally { $z.Dispose() }"';
  Exec('powershell.exe', PsCmd, '', SW_HIDE, ewWaitUntilTerminated, ResultCode);
end;

procedure InstallCuda12IfSelected();
var
  CudaDir, TmpZip, BaseUrl: String;
begin
  if not WizardIsTaskSelected('cudaruntime') then
    Exit;
  CudaDir := ExpandConstant('{localappdata}\VieNeu TTS Rust\runtime\cuda');
  ForceDirectories(CudaDir);
  FileCopy(ExpandConstant('{app}\cudart64_12.dll'), CudaDir + '\cudart64_12.dll', False);
  BaseUrl := 'https://developer.download.nvidia.com/compute/cuda/redist/';
  try
    TmpZip := ExpandConstant('{tmp}\cuda_nvrtc.zip');
    DownloadTemporaryFile(BaseUrl + 'cuda_nvrtc/windows-x86_64/cuda_nvrtc-windows-x86_64-12.6.85-archive.zip', 'cuda_nvrtc.zip', '', nil);
    ExtractDllFromZip(TmpZip, 'bin/nvrtc-builtins64_126.dll', CudaDir + '\nvrtc-builtins64_126.dll');
    ExtractDllFromZip(TmpZip, 'bin/nvrtc64_120_0.dll', CudaDir + '\nvrtc64_120_0.dll');
    DeleteFile(TmpZip);

    TmpZip := ExpandConstant('{tmp}\libcurand.zip');
    DownloadTemporaryFile(BaseUrl + 'libcurand/windows-x86_64/libcurand-windows-x86_64-10.3.7.77-archive.zip', 'libcurand.zip', '', nil);
    ExtractDllFromZip(TmpZip, 'bin/curand64_10.dll', CudaDir + '\curand64_10.dll');
    DeleteFile(TmpZip);

    TmpZip := ExpandConstant('{tmp}\libcublas.zip');
    DownloadTemporaryFile(BaseUrl + 'libcublas/windows-x86_64/libcublas-windows-x86_64-12.6.4.1-archive.zip', 'libcublas.zip', '', nil);
    ExtractDllFromZip(TmpZip, 'bin/cublasLt64_12.dll', CudaDir + '\cublasLt64_12.dll');
    ExtractDllFromZip(TmpZip, 'bin/cublas64_12.dll', CudaDir + '\cublas64_12.dll');
    DeleteFile(TmpZip);
  except
    // Non-fatal: users can also download CUDA runtime with 1 click inside VieNeu TTS Rust Settings.
  end;
end;

procedure CurStepChanged(CurStep: TSetupStep);
begin
  if CurStep = ssPostInstall then
  begin
    InstallWebView2IfMissing();
    InstallCuda12IfSelected();
  end;
end;
