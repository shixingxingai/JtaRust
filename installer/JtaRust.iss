; Inno Setup 6 脚本（规格书 §10.3）。
; 安装到 %LOCALAPPDATA%\Programs\JtaRust，免 UAC；卸载默认保留配置与历史。

#define AppName "JtaRust"
#ifndef AppVersion
  #define AppVersion "1.5.0"
#endif
#define AppPublisher "JtaRust contributors"
#define AppExeName "jta-rust.exe"

[Setup]
AppId={{4D3CA5CA-36AD-4258-83BF-817F3C2177A9}
AppName={#AppName}
AppVersion={#AppVersion}
AppVerName={#AppName} {#AppVersion}
AppPublisher={#AppPublisher}
DefaultDirName={localappdata}\Programs\{#AppName}
DefaultGroupName={#AppName}
OutputDir=..\dist
OutputBaseFilename=JtaRust-setup-{#AppVersion}
Compression=lzma2
SolidCompression=yes
PrivilegesRequired=lowest
UninstallDisplayIcon={app}\{#AppExeName}
DisableProgramGroupPage=yes
WizardStyle=modern
ArchitecturesInstallIn64BitMode=x64 arm64
MinVersion=10.0.17763

[Languages]
Name: "english"; MessagesFile: "compiler:Default.isl"
; 中文语言包不是所有 Inno Setup 安装都附带；缺失时不要让安装包编译失败。
; 需要中文安装界面时，把 ChineseSimplified.isl 放到仓库内并改用相对路径引用。

[Files]
Source: "..\target\x86_64-pc-windows-msvc\release\jta-rust.exe"; DestDir: "{app}"; DestName: "jta-rust.exe"; Flags: ignoreversion; Check: Is64BitInstallMode
#if FileExists("..\target\aarch64-pc-windows-msvc\release\jta-rust.exe")
Source: "..\target\aarch64-pc-windows-msvc\release\jta-rust.exe"; DestDir: "{app}"; DestName: "jta-rust.exe"; Flags: ignoreversion; Check: IsARM64
#endif
Source: "..\LICENSE-MIT"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\LICENSE-APACHE"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\NOTICE"; DestDir: "{app}\licenses"; Flags: ignoreversion
Source: "..\PRIVACY.md"; DestDir: "{app}\licenses"; Flags: ignoreversion

[Icons]
Name: "{group}\{#AppName}"; Filename: "{app}\{#AppExeName}"
Name: "{group}\Uninstall {#AppName}"; Filename: "{uninstallexe}"
Name: "{autodesktop}\{#AppName}"; Filename: "{app}\{#AppExeName}"; Tasks: desktopicon

[Tasks]
Name: "desktopicon"; Description: "Create desktop shortcut"; GroupDescription: "Additional icons:"

[Run]
Filename: "{app}\{#AppExeName}"; Description: "Launch JtaRust"; Flags: nowait postinstall skipifsilent

[Code]
// 卸载时询问是否删除配置与历史；默认保留（§10.3）。
procedure CurUninstallStepChanged(CurUninstallStep: TUninstallStep);
var
  Answer: Integer;
begin
  if CurUninstallStep = usPostUninstall then
  begin
    Answer := MsgBox('Delete JtaRust config and screenshots? (No = keep)',
      mbConfirmation, MB_YESNO);
    if Answer = IDYES then
    begin
      DelTree(ExpandConstant('{userappdata}\JtaRust'), True, True, True);
      // 旧品牌迁移过来的配置副本也一并清理。
      DelTree(ExpandConstant('{userappdata}\FramePin'), True, True, True);
      DelTree(ExpandConstant('{userappdata}\Pinframe'), True, True, True);
    end;
    // §6.6：卸载必须删掉自启项。单实例互斥体是内核对象，进程退出即释放，无需手工清理。
    RegDeleteKeyValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'JtaRust');
    RegDeleteKeyValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'FramePin');
    RegDeleteKeyValue(HKCU, 'Software\Microsoft\Windows\CurrentVersion\Run', 'Pinframe');
    // 日志与崩溃转储一律清理。
    DelTree(ExpandConstant('{localappdata}\JtaRust\logs'), True, True, True);
    DelTree(ExpandConstant('{localappdata}\FramePin\logs'), True, True, True);
    DelTree(ExpandConstant('{localappdata}\Pinframe\logs'), True, True, True);
  end;
end;
