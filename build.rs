fn main() {
    // Compute the existing filter cache stamp once per package, not per process.
    println!("cargo:rerun-if-changed=assets/blocker.zip");
    let pack = std::fs::read("assets/blocker.zip").expect("read bundled filters");
    let stamp = pack.iter().fold(0x811c_9dc5u32, |h, b| (h ^ *b as u32).wrapping_mul(0x0100_0193));
    println!("cargo:rustc-env=HYUN_FILTER_STAMP=site1-{stamp:08x}");
    println!("cargo:rerun-if-changed=assets/madify.ico");
    let mut res = winresource::WindowsResource::new();
    res.set_icon("assets/madify.ico");
    println!("cargo:rerun-if-changed=assets/hyun-private.ico");
    res.set_icon_with_id("assets/hyun-private.ico", "2");
    // Complete PE metadata: antivirus programs misjudge a file with a clear identity (company name, copyright,
    // version) less often than one without.
    res.set("ProductName", "HYUN");
    res.set("FileDescription", "HYUN Browser");
    res.set("CompanyName", "HYUN");
    res.set("LegalCopyright", "Copyright (C) 2026 Madriztra. MIT License.");
    res.set("OriginalFilename", "Madify.exe");
    // Application manifest: asInvoker (no admin prompt) plus the list of supported Windows versions. dpiAware is
    // not set here; DPI is still handled in code (main.rs) so that scaling behavior does not change.
    res.set_manifest(MANIFEST);
    res.compile().expect("gagal menanam resource ke exe");
}

const MANIFEST: &str = r#"<?xml version="1.0" encoding="UTF-8" standalone="yes"?>
<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <assemblyIdentity type="win32" name="HYUN.Browser" version="1.0.0.1" processorArchitecture="*"/>
  <trustInfo xmlns="urn:schemas-microsoft-com:asm.v3"><security><requestedPrivileges>
    <requestedExecutionLevel level="asInvoker" uiAccess="false"/>
  </requestedPrivileges></security></trustInfo>
  <compatibility xmlns="urn:schemas-microsoft-com:compatibility.v1"><application>
    <supportedOS Id="{35138b9a-5d96-4fbd-8e2d-a2440225f93a}"/>
    <supportedOS Id="{4a2f28e3-53b9-4441-ba9c-d69d4a4a6e38}"/>
    <supportedOS Id="{1f676c76-80e1-4239-95bb-83d0f6d0da78}"/>
    <supportedOS Id="{8e0f7a12-bfb3-4fe8-b9a5-48fd50a15a9a}"/>
  </application></compatibility>
</assembly>"#;
