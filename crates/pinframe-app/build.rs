//! M6：版本信息、原创图标与 DPI manifest（§10.2）。
//!
//! `winresource` 在 Windows 上调用 `rc.exe`；非 Windows 平台直接跳过，
//! 这样 `cargo check` 在纯逻辑环境也能通过。

/// 找含 `rc.exe` 的 Windows SDK bin 目录；找不到就返回 None，让 winresource 自行处理。
#[cfg(windows)]
fn find_toolkit() -> Option<String> {
    if let Ok(path) = std::env::var("PINFRAME_WINSDK") {
        return Some(path);
    }
    let roots = [
        r"C:\Program Files (x86)\Windows Kits\10\bin",
        r"C:\Program Files\Windows Kits\10\bin",
    ];
    let mut best: Option<(String, String)> = None;
    for root in roots {
        let Ok(versions) = std::fs::read_dir(root) else {
            continue;
        };
        for version in versions.flatten() {
            let x64 = version.path().join("x64");
            if !x64.join("rc.exe").exists() {
                continue;
            }
            let name = version.file_name().to_string_lossy().into_owned();
            let path = x64.to_string_lossy().into_owned();
            if best.as_ref().is_none_or(|(current, _)| name > *current) {
                best = Some((name, path));
            }
        }
    }
    best.map(|(_, path)| path)
}

fn main() {
    println!("cargo:rerun-if-changed=../../assets/icons/app.ico");
    println!("cargo:rerun-if-env-changed=PINFRAME_VERSION");

    #[cfg(windows)]
    {
        let version = std::env::var("PINFRAME_VERSION")
            .unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_owned());
        let mut parts = version.split('.');
        let major = parts.next().unwrap_or("0");
        let minor = parts.next().unwrap_or("0");
        let patch = parts.next().unwrap_or("0");
        let build = patch.parse::<u16>().unwrap_or(0);
        let numeric = format!("{major}.{minor}.{patch}.0");

        let mut resource = winresource::WindowsResource::new();
        // 优先用显式指定的 SDK bin 目录；否则扫描常见安装路径，避免 winresource
        // 默认走 reg.exe 查询注册表（受限环境里会被安全策略拦截）。
        if let Some(toolkit) = find_toolkit() {
            resource.set_toolkit_path(&toolkit);
        }
        resource.set_icon("../../assets/icons/app.ico");
        resource.set("ProductName", "Pinframe");
        resource.set("FileDescription", "Pinframe — 截图与贴图工具");
        resource.set("CompanyName", "Pinframe contributors");
        resource.set("LegalCopyright", "MIT OR Apache-2.0");
        resource.set("OriginalFilename", "pinframe.exe");
        resource.set("FileVersion", &numeric);
        resource.set("ProductVersion", &numeric);
        resource.set_version_info(
            winresource::VersionInfo::FILEVERSION,
            ((major.parse::<u16>().unwrap_or(0) as u64) << 48)
                | ((minor.parse::<u16>().unwrap_or(0) as u64) << 32)
                | ((build as u64) << 16),
        );
        resource.set_manifest(
            r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="Pinframe" version="1.0.0.0"/>
  <application xmlns="urn:schemas-microsoft-com:asm.v3">
    <windowsSettings>
      <dpiAware xmlns="http://schemas.microsoft.com/SMI/2005/WindowsSettings">true/pm</dpiAware>
      <dpiAwareness xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">PerMonitorV2,PerMonitor</dpiAwareness>
      <longPathAware xmlns="http://schemas.microsoft.com/SMI/2016/WindowsSettings">true</longPathAware>
    </windowsSettings>
  </application>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1">
    <application>
      <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
      <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
      <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}"/>
    </application>
  </compatibility>
</assembly>"#,
        );
        if let Err(err) = resource.compile() {
            println!("cargo:warning=资源编译失败（安装包将缺少图标/版本信息）：{err}");
        }
    }
}
