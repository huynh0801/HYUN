use super::*;
use std::io::{Read, Write};

#[test]
fn banding_versi() {
    assert!(newer("v1.0.1", "1.0.0") && newer("1.10", "1.9.9") && newer("2", "1.99.99"));
    assert!(newer("1.0.0", "1.0.0-rc.1") && newer("1.0.0-rc.2", "1.0.0-rc.1") && newer("1.0.0-rc2", "1.0.0-rc.1"));
    assert!(!newer("1.0.0-rc.1", "1.0.0-rc.1") && !newer("1.0.0-rc.1", "1.0.0"));
    assert!(!newer("1.0.0", "1.0.0") && !newer("0.9", "1.0.0") && !newer("beta", "1.0.0") && !newer("1.0.0.1", "1.0.0"));
}

#[test]
fn sumber_rilis_tolak_upstream_madify_dan_terima_hyun() {
    // Upstream Madify must always be rejected; HYUN's configured repository is accepted.
    assert!(source_for("https://github.com/madriztra/Madify").is_none());
    assert!(source_for("http://github.com/huynh0801/HYUN").is_none());
    assert!(source_for("https://evil.example/huynh0801/HYUN").is_none());
    // Stable builds use /releases/latest; prerelease builds use /releases?per_page=10 so RC updates are seen.
    let (api_stable, trusted) = source_for_version("https://github.com/huynh0801/HYUN", "1.0.0").unwrap();
    assert_eq!(api_stable, "https://api.github.com/repos/huynh0801/HYUN/releases/latest");
    assert_eq!(trusted, "https://github.com/huynh0801/HYUN/releases/download/");
    let (api_rc, _) = source_for_version("https://github.com/huynh0801/HYUN", "1.0.0-rc.1").unwrap();
    assert_eq!(api_rc, "https://api.github.com/repos/huynh0801/HYUN/releases?per_page=10");
}

#[test]
fn pilih_prerelease_tertinggi_dan_abaikan_draft() {
    let sha = "a".repeat(64);
    let base = "https://github.com/huynh0801/HYUN/releases/download/";
    let list: serde_json::Value = serde_json::json!([
        {"tag_name":"v1.0.0-rc.3","draft":true,"prerelease":true,"assets":[{"name":"HYUN-Setup-1.0-RC3.exe","browser_download_url":format!("{base}v1.0.0-rc.3/HYUN-Setup-1.0-RC3.exe"),"digest":format!("sha256:{sha}")}]},
        {"tag_name":"v1.0.0-rc.2","draft":false,"prerelease":true,"assets":[{"name":"HYUN-Setup-1.0-RC2.exe","browser_download_url":format!("{base}v1.0.0-rc.2/HYUN-Setup-1.0-RC2.exe"),"digest":format!("sha256:{sha}")}]}
    ]);
    // RC1 picks RC2 (skips draft RC3)
    let picked = list.as_array().unwrap().iter().filter_map(|x| extract_release(x, base, "1.0.0-rc.1")).max_by_key(|n| version_key(&n.version)).unwrap();
    assert_eq!(picked.version, "1.0.0-rc.2");
    // Stable 0.9.0 skips prereleases
    assert!(extract_release(&list[1], base, "0.9.0").is_none());
}

#[test]
fn cocokkan_nama_aset_installer_hyun() {
    assert!(is_hyun_setup_asset("HYUN-Setup.exe"));
    assert!(is_hyun_setup_asset("HYUN-Setup-1.0-RC1.exe"));
    assert!(is_hyun_setup_asset("HYUN-Setup-1.0.0.exe"));
    assert!(!is_hyun_setup_asset("HYUN-Setup-.exe"));
    assert!(!is_hyun_setup_asset("../HYUN-Setup.exe"));
    assert!(!is_hyun_setup_asset("Other.exe"));
}

/// A fake server replaces GitHub: HYUN-Setup.exe with valid SHA-256 is accepted; wrong digest,
/// malformed SHA-256, foreign URL, and path traversal are all rejected cleanly without leaving partial files.
#[test]
fn unduh_dan_cocokkan_sidik() {
    let srv = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}/", srv.local_addr().unwrap());
    let good: String = sha256(b"ISI INSTALLER HYUN").iter().map(|b| format!("{b:02X}")).collect();
    let json = |name: &str, sha: &str, host: &str| {
        format!(r#"{{"tag_name":"v9.1.0","assets":[{{"name":"{name}","browser_download_url":"{host}setup","digest":"sha256:{sha}"}}]}}"#)
    };
    let pages = [
        json("HYUN-Setup-1.0-RC2.exe", &good, &base),
        json("HYUN-Setup.exe", &"0".repeat(64), &base),
        json("HYUN-Setup.exe", &good, "http://lain.test/"),
        json("HYUN-Setup.exe", "not-a-valid-sha", &base),
        json("HYUN-Setup.exe", &good, &format!("{base}../escape/")),
    ];
    std::thread::spawn(move || {
        for c in srv.incoming() {
            let mut c = c.unwrap();
            let mut b = [0u8; 2048];
            let n = c.read(&mut b).unwrap();
            let req = String::from_utf8_lossy(&b[..n]).into_owned();
            let body = match req.split(' ').nth(1).unwrap() {
                "/setup" => "ISI INSTALLER HYUN",
                p => &pages[p[1..].parse::<usize>().unwrap()],
            };
            write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap();
        }
    });
    let dir = std::env::temp_dir().join(format!("hyun-uji-update-{}", std::process::id()));
    let n = check(&format!("{base}0"), &base).unwrap();
    assert_eq!(n.version, "9.1.0");
    assert_eq!(n.asset, "HYUN-Setup-1.0-RC2.exe");
    let f = fetch(&n, &dir).unwrap();
    assert_eq!(f.file_name().unwrap(), "HYUN-Setup-1.0-RC2.exe");
    assert_eq!(std::fs::read(&f).unwrap(), b"ISI INSTALLER HYUN");
    assert!(!dir.join("HYUN-Setup-1.0-RC2.exe.part").exists());
    std::fs::remove_file(&f).unwrap();

    // Wrong digest fails and leaves neither target nor .part file
    assert!(fetch(&check(&format!("{base}1"), &base).unwrap(), &dir).is_err());
    assert!(!f.exists());
    assert!(!dir.join("HYUN-Setup.exe.part").exists());

    // Foreign host, malformed SHA-256, and path traversal are all rejected at check()
    assert!(check(&format!("{base}2"), &base).is_none());
    assert!(check(&format!("{base}3"), &base).is_none());
    assert!(check(&format!("{base}4"), &base).is_none());
    let _ = std::fs::remove_dir_all(&dir);
}
