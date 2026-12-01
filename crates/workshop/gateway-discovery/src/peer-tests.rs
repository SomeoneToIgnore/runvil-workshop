use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use super::{
    GATEWAY_BUNDLE_NAME, Layout, PLUGIN_DIR_NAME, WORKSHOP_APPIMAGE_NAME, WORKSHOP_BUNDLE_NAME,
    app_bundle, bundle_exe, first_file, gateway_candidates, installed_gateway,
    installed_plugin_dir, plugin_dir, running_appimage,
};

fn plant(root: &Path, relative: &Path) -> PathBuf {
    let path = root.join(relative);
    std::fs::create_dir_all(path.parent().expect("parent")).expect("create dirs");
    std::fs::write(&path, b"").expect("plant file");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
            .expect("mark executable");
    }
    path
}

fn gateway_for(layout: Layout, workshop_exe: &Path, appimage: Option<&Path>) -> Option<PathBuf> {
    first_file(gateway_candidates(layout, workshop_exe, appimage))
}

#[test]
fn gateway_peer_lookup_follows_each_platform_layout() {
    type Case = (
        &'static str,
        Layout,
        &'static [&'static str],
        &'static str,
        Option<&'static str>,
        Option<&'static str>,
    );
    const CASES: &[Case] = &[
        (
            "windows sibling",
            Layout::Windows,
            &["runvil-workshop.exe", "runvil-gateway.exe"],
            "runvil-workshop.exe",
            None,
            Some("runvil-gateway.exe"),
        ),
        (
            "macos dev tree",
            Layout::MacOs,
            &[
                "target/debug/runvil-workshop",
                "target/debug/runvil-gateway",
            ],
            "target/debug/runvil-workshop",
            None,
            Some("target/debug/runvil-gateway"),
        ),
        (
            "linux dev tree",
            Layout::Linux,
            &[
                "target/debug/runvil-workshop",
                "target/debug/runvil-gateway",
            ],
            "target/debug/runvil-workshop",
            None,
            Some("target/debug/runvil-gateway"),
        ),
        (
            "macos sibling bundles",
            Layout::MacOs,
            &[
                "Runvil Workshop.app/Contents/MacOS/runvil-workshop",
                "Runvil Gateway.app/Contents/MacOS/runvil-gateway",
            ],
            "Runvil Workshop.app/Contents/MacOS/runvil-workshop",
            None,
            Some("Runvil Gateway.app/Contents/MacOS/runvil-gateway"),
        ),
        (
            "macos loose exe ignores bundle",
            Layout::MacOs,
            &["Runvil Gateway.app/Contents/MacOS/runvil-gateway"],
            "Contents/MacOS/runvil-workshop",
            None,
            None,
        ),
        (
            "linux beside appimage",
            Layout::Linux,
            &["Runvil/Runvil-Workshop.AppImage", "Runvil/runvil-gateway"],
            "mount/usr/bin/runvil-workshop",
            Some("Runvil/Runvil-Workshop.AppImage"),
            Some("Runvil/runvil-gateway"),
        ),
        (
            "linux prefers appimage sibling over mount",
            Layout::Linux,
            &[
                "Runvil/Runvil-Workshop.AppImage",
                "Runvil/runvil-gateway",
                "mount/usr/bin/runvil-workshop",
                "mount/usr/bin/runvil-gateway",
            ],
            "mount/usr/bin/runvil-workshop",
            Some("Runvil/Runvil-Workshop.AppImage"),
            Some("Runvil/runvil-gateway"),
        ),
        (
            "windows missing peer",
            Layout::Windows,
            &["runvil-workshop.exe", "elsewhere/runvil-gateway.exe"],
            "runvil-workshop.exe",
            None,
            None,
        ),
        (
            "macos missing peer",
            Layout::MacOs,
            &["runvil-workshop", "elsewhere/runvil-gateway"],
            "runvil-workshop",
            None,
            None,
        ),
        (
            "linux missing peer",
            Layout::Linux,
            &["runvil-workshop", "elsewhere/runvil-gateway"],
            "runvil-workshop",
            None,
            None,
        ),
    ];

    for &(label, layout, planted, workshop, appimage, expected) in CASES {
        let root = tempfile::TempDir::new().expect("tempdir");
        for relative in planted {
            plant(root.path(), Path::new(relative));
        }
        let workshop = root.path().join(workshop);
        let appimage = appimage.map(|rel| root.path().join(rel));
        let expected = expected.map(|rel| root.path().join(rel));
        assert_eq!(
            gateway_for(layout, &workshop, appimage.as_deref()),
            expected,
            "{label}"
        );
    }

    let root = tempfile::TempDir::new().expect("tempdir");
    assert_eq!(
        installed_gateway(&root.path().join("absent").join("runvil-gateway"), None),
        None,
        "absent install dir"
    );
    assert_eq!(GATEWAY_BUNDLE_NAME, "Runvil Gateway.app");
}

#[test]
fn running_appimage_requires_matching_absolute_appimage_and_mount() {
    type Case<'a> = (&'static str, Option<&'a OsStr>, Option<&'a OsStr>, bool);

    let root = tempfile::TempDir::new().expect("tempdir");
    let mount = root.path().join(".mount_PromptXYZ");
    let workshop = mount.join("usr").join("bin").join("runvil-workshop");
    let appimage = root.path().join("Runvil").join(WORKSHOP_APPIMAGE_NAME);
    let other_mount = root.path().join(".mount_CodeXYZ");
    let prefix_mount = root.path().join(".mount_Prompt");
    let other_appimage = root.path().join("Apps").join("Code.AppImage");

    let cases: &[Case<'_>] = &[
        (
            "matching mount and appimage",
            Some(appimage.as_os_str()),
            Some(mount.as_os_str()),
            true,
        ),
        (
            "inherited foreign appimage",
            Some(other_appimage.as_os_str()),
            Some(other_mount.as_os_str()),
            false,
        ),
        (
            "prefix-only appdir",
            Some(appimage.as_os_str()),
            Some(prefix_mount.as_os_str()),
            false,
        ),
        (
            "relative appimage",
            Some(OsStr::new(WORKSHOP_APPIMAGE_NAME)),
            Some(mount.as_os_str()),
            false,
        ),
        (
            "empty appimage",
            Some(OsStr::new("")),
            Some(mount.as_os_str()),
            false,
        ),
        (
            "empty appdir",
            Some(appimage.as_os_str()),
            Some(OsStr::new("")),
            false,
        ),
        ("missing appdir", Some(appimage.as_os_str()), None, false),
        ("missing appimage", None, Some(mount.as_os_str()), false),
    ];

    for &(label, image, appdir, expect_found) in cases {
        let expected = expect_found.then(|| appimage.clone());
        assert_eq!(
            running_appimage(&workshop, image, appdir),
            expected,
            "{label}"
        );
    }
}

#[cfg(unix)]
#[test]
fn an_appimage_counts_when_appdir_reaches_the_mount_through_a_symlink() {
    let root = tempfile::TempDir::new().expect("tempdir");
    let mount = root.path().join(".mount_PromptXYZ");
    std::fs::create_dir_all(&mount).expect("create the mount");
    let link = root.path().join("tmp-link");
    std::os::unix::fs::symlink(&mount, &link).expect("link to the mount");
    let workshop = std::fs::canonicalize(&mount)
        .expect("resolve the mount")
        .join("usr/bin/runvil-workshop");
    let appimage = root.path().join("Runvil").join(WORKSHOP_APPIMAGE_NAME);

    assert_eq!(
        running_appimage(
            &workshop,
            Some(appimage.as_os_str()),
            Some(link.as_os_str())
        ),
        Some(appimage)
    );
}

#[cfg(unix)]
#[test]
fn a_peer_without_an_execute_bit_is_not_found() {
    use std::os::unix::fs::PermissionsExt as _;
    let root = tempfile::TempDir::new().expect("tempdir");
    let workshop = plant(root.path(), Path::new("runvil-workshop"));
    let gateway = plant(root.path(), Path::new("runvil-gateway"));
    assert_eq!(
        gateway_for(Layout::Linux, &workshop, None),
        Some(gateway.clone())
    );
    std::fs::set_permissions(&gateway, std::fs::Permissions::from_mode(0o644)).expect("chmod");
    assert_eq!(gateway_for(Layout::Linux, &workshop, None), None);
}

#[test]
fn app_bundle_detects_only_valid_macos_bundle_executables() {
    const CASES: &[(&str, &str, Option<&str>)] = &[
        (
            "valid macos app bundle",
            "/Applications/Runvil.app/Contents/MacOS/runvil-gateway",
            Some("/Applications/Runvil.app"),
        ),
        (
            "unbundled usr local bin",
            "/usr/local/bin/runvil-gateway",
            None,
        ),
        (
            "partial path at MacOS",
            "/Applications/Runvil.app/Contents/MacOS",
            None,
        ),
        (
            "non-app parent",
            "/opt/x/Contents/MacOS/runvil-gateway",
            None,
        ),
        (
            "wrong Contents subdir",
            "/Applications/Runvil.app/Contents/Resources/runvil-gateway",
            None,
        ),
        ("bare executable name", "runvil-gateway", None),
    ];

    for &(label, exe, expected) in CASES {
        assert_eq!(
            app_bundle(Path::new(exe)),
            expected.map(Path::new),
            "{label}"
        );
    }
}

#[test]
fn plugin_dir_follows_layout_bundle_and_appimage_rules() {
    type Case<'a> = (&'static str, Layout, &'a Path, Option<&'a Path>, PathBuf);

    let install = Path::new("install");
    let unbundled = install.join("runvil-workshop");
    let apps = Path::new("Applications").join("Runvil");
    let bundled = bundle_exe(&apps, WORKSHOP_BUNDLE_NAME, "runvil-workshop");
    let appimage = Path::new("opt").join("Runvil").join(WORKSHOP_APPIMAGE_NAME);
    let mounted = Path::new("mount/usr/bin/runvil-workshop");
    let beside_mount = Path::new("mount/usr/bin").join(PLUGIN_DIR_NAME);

    let cases: &[Case<'_>] = &[
        (
            "windows unbundled",
            Layout::Windows,
            &unbundled,
            None,
            install.join(PLUGIN_DIR_NAME),
        ),
        (
            "macos unbundled",
            Layout::MacOs,
            &unbundled,
            None,
            install.join(PLUGIN_DIR_NAME),
        ),
        (
            "linux unbundled",
            Layout::Linux,
            &unbundled,
            None,
            install.join(PLUGIN_DIR_NAME),
        ),
        (
            "macos bundle uses Resources",
            Layout::MacOs,
            &bundled,
            None,
            apps.join(WORKSHOP_BUNDLE_NAME)
                .join("Contents/Resources")
                .join(PLUGIN_DIR_NAME),
        ),
        (
            "windows ignores macos bundle",
            Layout::Windows,
            &bundled,
            None,
            apps.join(WORKSHOP_BUNDLE_NAME)
                .join("Contents/MacOS")
                .join(PLUGIN_DIR_NAME),
        ),
        (
            "linux appimage uses usr/lib/runvil",
            Layout::Linux,
            mounted,
            Some(&appimage),
            Path::new("mount/usr/lib/runvil").join(PLUGIN_DIR_NAME),
        ),
        (
            "linux without appimage sits beside exe",
            Layout::Linux,
            mounted,
            None,
            beside_mount.clone(),
        ),
        (
            "windows ignores appimage",
            Layout::Windows,
            mounted,
            Some(&appimage),
            beside_mount.clone(),
        ),
        (
            "macos ignores appimage",
            Layout::MacOs,
            mounted,
            Some(&appimage),
            beside_mount,
        ),
    ];

    for &(label, layout, workshop, appimage_path, ref expected) in cases {
        assert_eq!(
            plugin_dir(layout, workshop, appimage_path),
            Some(expected.clone()),
            "{label}"
        );
    }
    assert_eq!(
        installed_plugin_dir(Path::new(""), None),
        None,
        "empty path has no plugin dir"
    );
}
