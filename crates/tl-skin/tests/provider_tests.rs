use sha2::{Digest, Sha256};
use std::{fs, path::Path};
use tl_core::{GameInstance, LoaderKind, LoaderSpec, OfflineProfile};
use tl_skin::{
    encode_png,
    provider::{
        predicted_game_uuid, CustomSkinLoaderLocal, ProviderContext, ProviderMod, ProviderReason,
        SkinProvider,
    },
    Model, SkinImage, SkinLibrary, Visibility,
};

fn png() -> Vec<u8> {
    encode_png(&SkinImage {
        height: 64,
        rgba: vec![255; 64 * 64 * 4],
    })
    .unwrap()
}
fn fabric(profile: &OfflineProfile) -> GameInstance {
    GameInstance::new(
        "Skin Test",
        "1.21.1",
        LoaderSpec {
            kind: LoaderKind::Fabric,
            version: Some("0.16.10".into()),
        },
        profile.id,
    )
    .unwrap()
}
fn vanilla(profile: &OfflineProfile) -> GameInstance {
    GameInstance::new(
        "Vanilla",
        "1.21.1",
        LoaderSpec {
            kind: LoaderKind::Vanilla,
            version: None,
        },
        profile.id,
    )
    .unwrap()
}
fn mod_jar(dir: &Path) -> String {
    fs::create_dir_all(dir.join("mods")).unwrap();
    let bytes = b"PK\x03\x04verified-fixture-only-not-a-real-mod";
    fs::write(dir.join("mods").join("CustomSkinLoader-test.jar"), bytes).unwrap();
    format!("{:x}", Sha256::digest(bytes))
}
fn ctx<'a>(
    profile: &'a OfflineProfile,
    instance: &'a GameInstance,
    dir: &'a Path,
    consent: bool,
    hash: Option<&'a str>,
) -> ProviderContext<'a> {
    ProviderContext {
        profile,
        instance,
        game_dir: dir,
        consent,
        client_mod: hash.map(|h| ProviderMod {
            mod_id: "customskinloader",
            jar_filename: "CustomSkinLoader-test.jar",
            expected_sha256: h,
        }),
    }
}

#[test]
fn vanilla_fails_safe_even_with_a_local_mod_file() {
    let dir = tempfile::tempdir().unwrap();
    let mut library = SkinLibrary::open(dir.path().join("catalog")).unwrap();
    let mut p = OfflineProfile::new("LocalPlayer").unwrap();
    let id = library
        .import_png("Classic", &png(), Model::Classic)
        .unwrap()
        .id;
    library
        .assign_foundation_profile(&mut p, id, Model::Classic)
        .unwrap();
    let hash = mod_jar(dir.path());
    let instance = vanilla(&p);
    let context = ctx(&p, &instance, dir.path(), true, Some(&hash));
    let state = CustomSkinLoaderLocal.stage(&library, &context).unwrap();
    assert_eq!(state.status, Visibility::PreviewOnly);
    assert_eq!(state.reason, ProviderReason::UnsupportedVanilla);
    assert!(!dir.path().join("CustomSkinLoader").exists());
}

#[test]
fn missing_mod_consent_and_wrong_digest_remain_preview_only() {
    let dir = tempfile::tempdir().unwrap();
    let mut library = SkinLibrary::open(dir.path().join("catalog")).unwrap();
    let mut p = OfflineProfile::new("SkinTester").unwrap();
    let id = library
        .import_png("Classic", &png(), Model::Classic)
        .unwrap()
        .id;
    library
        .assign_foundation_profile(&mut p, id, Model::Classic)
        .unwrap();
    let i = fabric(&p);
    let provider = CustomSkinLoaderLocal;
    assert_eq!(
        provider
            .check(&library, &ctx(&p, &i, dir.path(), false, None))
            .reason,
        ProviderReason::ConsentRequired
    );
    assert_eq!(
        provider
            .check(&library, &ctx(&p, &i, dir.path(), true, None))
            .reason,
        ProviderReason::ModMissingOrUntrusted
    );
    let hash = mod_jar(dir.path());
    assert_eq!(
        provider
            .check(
                &library,
                &ctx(&p, &i, dir.path(), true, Some(&"0".repeat(64)))
            )
            .reason,
        ProviderReason::ModMissingOrUntrusted
    );
    assert_eq!(
        provider
            .check(&library, &ctx(&p, &i, dir.path(), true, Some(&hash)))
            .status,
        Visibility::ProviderReadyUnverified
    );
    assert!(!dir.path().join("CustomSkinLoader").exists());
}

#[test]
fn stage_then_restart_is_idempotent_and_external_edits_are_blocked() {
    let dir = tempfile::tempdir().unwrap();
    let library_dir = dir.path().join("library");
    let mut library = SkinLibrary::open(&library_dir).unwrap();
    let mut p = OfflineProfile::new("SkinTester").unwrap();
    let id = library
        .import_png("Skin", &png(), Model::Classic)
        .unwrap()
        .id;
    library
        .assign_foundation_profile(&mut p, id, Model::Classic)
        .unwrap();
    let i = fabric(&p);
    let hash = mod_jar(dir.path());
    let request = ctx(&p, &i, dir.path(), true, Some(&hash));
    let adapter = CustomSkinLoaderLocal;
    let first = adapter.stage(&library, &request).unwrap();
    assert_eq!(first.status, Visibility::ProviderReadyUnverified);
    assert_eq!(first.model, Some(Model::Classic));
    let staged = first.target.unwrap();
    assert!(staged.ends_with("CustomSkinLoader/LocalSkin/skins/SkinTester.png"));
    assert_eq!(fs::read(&staged).unwrap(), library.export_png(id).unwrap());
    assert_eq!(
        adapter.stage(&library, &request).unwrap().status,
        Visibility::ProviderReadyUnverified
    );
    drop(library);
    let reopened = SkinLibrary::open(&library_dir).unwrap();
    assert_eq!(
        adapter.stage(&reopened, &request).unwrap().status,
        Visibility::ProviderReadyUnverified
    );
    fs::write(&staged, b"external-edit").unwrap();
    let conflict = adapter.check(&reopened, &request);
    assert_eq!(conflict.reason, ProviderReason::AssetConflict);
    assert_eq!(conflict.status, Visibility::PreviewOnly);
    assert!(adapter.stage(&reopened, &request).unwrap().target.is_none());
    assert_eq!(fs::read(&staged).unwrap(), b"external-edit");
}

#[test]
fn slim_override_and_mismatched_instance_never_stage() {
    let dir = tempfile::tempdir().unwrap();
    let mut library = SkinLibrary::open(dir.path().join("catalog")).unwrap();
    let mut p = OfflineProfile::new("SkinTester").unwrap();
    let id = library
        .import_png("Skin", &png(), Model::Classic)
        .unwrap()
        .id;
    library
        .assign_foundation_profile(&mut p, id, Model::Classic)
        .unwrap();
    let instance = fabric(&p);
    library
        .assign_instance_override(
            instance.id,
            tl_core::SkinSelection {
                profile_id: p.id,
                skin_id: id,
                model: Model::Slim,
                cape_id: None,
            },
        )
        .unwrap();
    let hash = mod_jar(dir.path());
    let provider = CustomSkinLoaderLocal;
    assert_eq!(
        provider
            .check(&library, &ctx(&p, &instance, dir.path(), true, Some(&hash)))
            .reason,
        ProviderReason::SlimModelNotConfirmed
    );
    let mut foreign = fabric(&p);
    foreign.profile_id = uuid::Uuid::new_v4();
    assert_eq!(
        provider
            .check(&library, &ctx(&p, &foreign, dir.path(), true, Some(&hash)))
            .reason,
        ProviderReason::ProfileOrInstanceMismatch
    );
    assert!(!dir.path().join("CustomSkinLoader").exists());
}

#[test]
fn profile_switch_distinct_usernames_and_managed_overwrite() {
    let dir = tempfile::tempdir().unwrap();
    let mut library = SkinLibrary::open(dir.path().join("library")).unwrap();
    let hash = mod_jar(dir.path());
    let adapter = CustomSkinLoaderLocal;
    for username in ["FirstUser", "SecondUser"] {
        let mut profile = OfflineProfile::new(username).unwrap();
        let skin = library
            .import_png(username, &png(), Model::Classic)
            .unwrap();
        library
            .assign_foundation_profile(&mut profile, skin.id, Model::Classic)
            .unwrap();
        let instance = fabric(&profile);
        let request = ctx(&profile, &instance, dir.path(), true, Some(&hash));
        let result = adapter.stage(&library, &request).unwrap();
        assert_eq!(result.status, Visibility::ProviderReadyUnverified);
        assert!(result.target.unwrap().exists());
    }
    assert!(dir
        .path()
        .join("CustomSkinLoader/LocalSkin/skins/FirstUser.png")
        .exists());
    assert!(dir
        .path()
        .join("CustomSkinLoader/LocalSkin/skins/SecondUser.png")
        .exists());
    assert_ne!(
        predicted_game_uuid(&OfflineProfile::new("FirstUser").unwrap()).unwrap(),
        predicted_game_uuid(&OfflineProfile::new("SecondUser").unwrap()).unwrap()
    );
}

#[test]
fn unmanaged_target_file_is_never_overwritten() {
    let dir = tempfile::tempdir().unwrap();
    let mut library = SkinLibrary::open(dir.path().join("library")).unwrap();
    let mut p = OfflineProfile::new("SkinTester").unwrap();
    let skin = library.import_png("Test", &png(), Model::Classic).unwrap();
    library
        .assign_foundation_profile(&mut p, skin.id, Model::Classic)
        .unwrap();
    let hash = mod_jar(dir.path());
    let path = dir.path().join("CustomSkinLoader/LocalSkin/skins");
    fs::create_dir_all(&path).unwrap();
    fs::write(path.join("SkinTester.png"), b"user-owned").unwrap();
    let instance = fabric(&p);
    let request = ctx(&p, &instance, dir.path(), true, Some(&hash));
    assert_eq!(
        CustomSkinLoaderLocal.check(&library, &request).reason,
        ProviderReason::AssetConflict
    );
    assert_eq!(
        CustomSkinLoaderLocal
            .stage(&library, &request)
            .unwrap()
            .status,
        Visibility::PreviewOnly
    );
    assert_eq!(
        fs::read(path.join("SkinTester.png")).unwrap(),
        b"user-owned"
    );
}

#[test]
fn forge_local_config_classic_slim_and_external_conflicts() {
    use tl_skin::provider::configure_forge_local;
    let dir = tempfile::tempdir().unwrap();
    configure_forge_local(dir.path(), &Model::Classic).unwrap();
    let path = dir.path().join("CustomSkinLoader/CustomSkinLoader.json");
    let read = || serde_json::from_slice::<serde_json::Value>(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(read()["loadlist"][0]["model"], "default");
    assert_eq!(read()["loadlist"][0]["type"], "Legacy");
    assert_eq!(
        read()["loadlist"][0]["skin"],
        "LocalSkin/skins/{USERNAME}.png"
    );
    assert_eq!(read()["loadlist"].as_array().unwrap().len(), 1);
    configure_forge_local(dir.path(), &Model::Slim).unwrap();
    assert_eq!(read()["loadlist"][0]["model"], "slim");
    let mut changed = read();
    changed["loadlist"][0]["skin"] = serde_json::json!("https://example.org/{USERNAME}.png");
    fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
    assert!(configure_forge_local(dir.path(), &Model::Classic).is_err());
    assert_eq!(read(), changed);
}

#[test]
fn forge_slim_provider_stages_a_selected_texture() {
    let dir = tempfile::tempdir().unwrap();
    let mut library = SkinLibrary::open(dir.path().join("library")).unwrap();
    let mut profile = OfflineProfile::new("ForgeSkin").unwrap();
    let skin = library.import_png("Slim", &png(), Model::Slim).unwrap();
    library
        .assign_foundation_profile(&mut profile, skin.id, Model::Slim)
        .unwrap();
    for (version, loader) in [("1.16.5", "36.2.29"), ("1.20.1", "47.4.0")] {
        let instance = GameInstance::new(
            "Forge",
            version,
            LoaderSpec {
                kind: LoaderKind::Forge,
                version: Some(loader.into()),
            },
            profile.id,
        )
        .unwrap();
        let game_dir = dir.path().join(version);
        let hash = mod_jar(&game_dir);
        let report = CustomSkinLoaderLocal
            .stage(
                &library,
                &ctx(&profile, &instance, &game_dir, true, Some(&hash)),
            )
            .unwrap();
        assert_eq!(report.status, Visibility::ProviderReadyUnverified);
        assert_eq!(report.model, Some(Model::Slim));
    }
}

fn png_height(height: u32) -> Vec<u8> {
    encode_png(&SkinImage {
        height,
        rgba: vec![255; 64 * height as usize * 4],
    })
    .unwrap()
}

#[test]
fn forge_config_opt_in_adds_lan_source_and_opt_out_removes_stale_root() {
    use tl_skin::provider::configure_forge;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("CustomSkinLoader/CustomSkinLoader.json");
    let root = "http://192.168.1.42:8765/";

    configure_forge(dir.path(), &Model::Classic, Some(root)).unwrap();
    let active: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let sources = active["loadlist"].as_array().unwrap();
    assert_eq!(sources.len(), 2);
    assert_eq!(sources[0]["name"], "TLaunchCraftLocal");
    assert_eq!(sources[0]["type"], "Legacy");
    assert_eq!(sources[0]["skin"], "LocalSkin/skins/{USERNAME}.png");
    assert_eq!(sources[1]["name"], "TLaunchCraftLAN");
    assert_eq!(sources[1]["type"], "CustomSkinAPI");
    assert_eq!(sources[1]["root"], root);

    // The same config writer is invoked on Singleplayer / LAN-disabled launches.
    tl_skin::provider::configure_forge_local(dir.path(), &Model::Classic).unwrap();
    let local_only: serde_json::Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(local_only["loadlist"].as_array().unwrap().len(), 1);
    assert_eq!(local_only["loadlist"][0]["name"], "TLaunchCraftLocal");
    assert!(!fs::read_to_string(&path).unwrap().contains("192.168.1.42"));
}

#[test]
fn skin_service_root_rejects_non_private_or_malformed_urls() {
    use tl_skin::provider::validate_skin_service_root;
    assert!(validate_skin_service_root("http://192.168.1.42:8765/").is_ok());
    assert!(validate_skin_service_root("http://26.12.34.56:8765/").is_ok());
    assert!(validate_skin_service_root("http://100.64.1.2:8765/").is_ok());
    for root in [
        "http://192.168.1.42:8765",
        "http://192.168.1.42:8765/{username}",
        "http://8.8.8.8:8765/",
        "http://0.0.0.0:8765/",
        "http://127.0.0.1:8765/",
        "http://169.254.1.2:8765/",
        "http://user:pass@192.168.1.42:8765/",
        "https://192.168.1.42:8765/",
        "http://localhost:8765/",
        "http://192.168.1.42:0/",
    ] {
        assert!(
            validate_skin_service_root(root).is_err(),
            "root should be rejected: {root}"
        );
    }
}

#[test]
fn guest_skin_upload_payload_supports_classic_and_slim_but_not_legacy_slim() {
    use tl_skin::provider::prepare_skin_upload;
    let root = "http://10.0.0.8:9000/";
    let token = "test-session-token-never-log";
    let peer_id = "peer-guest-001";

    let classic_bytes = png_height(32);
    let classic = prepare_skin_upload(
        root,
        token,
        peer_id,
        "GuestClassic",
        &Model::Classic,
        &classic_bytes,
    )
    .unwrap();
    assert_eq!(classic.endpoint(), "http://10.0.0.8:9000/api/v1/skins");
    assert_eq!(classic.offline_username(), "GuestClassic");
    assert_eq!(classic.skin_model(), "classic");
    assert_eq!(classic.peer_id(), peer_id);
    assert_eq!(classic.png_bytes(), classic_bytes);
    assert_eq!(
        classic.skin_sha256(),
        &format!("{:x}", sha2::Sha256::digest(&classic_bytes))
    );

    let slim_bytes = png_height(64);
    let slim =
        prepare_skin_upload(root, token, peer_id, "GuestSlim", &Model::Slim, &slim_bytes).unwrap();
    assert_eq!(slim.skin_model(), "slim");
    assert_eq!(slim.png_bytes(), slim_bytes);

    let legacy_slim = png_height(32);
    assert!(prepare_skin_upload(
        root,
        token,
        peer_id,
        "GuestSlim",
        &Model::Slim,
        &legacy_slim,
    )
    .is_err());
}

#[test]
fn guest_upload_is_noop_without_lan_and_rejects_partial_session() {
    use tl_skin::provider::upload_lan_skin;
    let bytes = png_height(64);
    assert_eq!(
        upload_lan_skin(None, None, None, "GuestPlayer", &Model::Classic, &bytes,).unwrap(),
        None
    );
    assert!(upload_lan_skin(
        Some("http://192.168.1.20:8080/"),
        Some("session-token"),
        None,
        "GuestPlayer",
        &Model::Classic,
        &bytes,
    )
    .is_err());
}

#[test]
fn guest_skin_upload_http_request_matches_all_six_g72_contract_headers() {
    use tl_skin::provider::prepare_skin_upload;

    let bytes = png_height(64);
    let request = prepare_skin_upload(
        "http://10.0.0.8:9000/",
        "opaque-session-token",
        "peer-guest-001",
        "GuestPlayer",
        &Model::Slim,
        &bytes,
    )
    .unwrap();

    let sha256 = request.skin_sha256().to_owned();
    assert_eq!(sha256.len(), 64);
    assert!(sha256
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));

    let mut wire = Vec::new();
    request.write_http_request(&mut wire).unwrap();
    let boundary = wire
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("HTTP header terminator");
    let header = std::str::from_utf8(&wire[..boundary]).unwrap();

    assert!(header.starts_with("POST /api/v1/skins HTTP/1.1"));
    let required_headers = [
        "X-Session-Token: opaque-session-token",
        "X-Peer-Id: peer-guest-001",
        "X-Offline-Username: GuestPlayer",
        "X-Skin-Model: slim",
        &format!("X-Skin-Sha256: {sha256}"),
        "Content-Type: image/png",
    ];
    for expected in required_headers {
        assert!(
            header.lines().any(|line| line == expected),
            "missing or mismatched G7.2 header: {expected}"
        );
    }
    assert!(!header
        .lines()
        .any(|line| line.starts_with("Authorization:")));
    assert_eq!(
        header
            .lines()
            .filter(|line| line.starts_with("X-Session-Token:"))
            .count(),
        1
    );
    assert_eq!(
        header
            .lines()
            .filter(|line| line.starts_with("X-Peer-Id:"))
            .count(),
        1
    );
    assert_eq!(
        header
            .lines()
            .filter(|line| line.starts_with("X-Offline-Username:"))
            .count(),
        1
    );
    assert_eq!(
        header
            .lines()
            .filter(|line| line.starts_with("X-Skin-Model:"))
            .count(),
        1
    );
    assert_eq!(
        header
            .lines()
            .filter(|line| line.starts_with("X-Skin-Sha256:"))
            .count(),
        1
    );
    assert_eq!(
        header
            .lines()
            .filter(|line| line.starts_with("Content-Type:"))
            .count(),
        1
    );
    assert_eq!(&wire[boundary + 4..], bytes.as_slice());
}
