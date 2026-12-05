//! Isolated Server fixture supplies a disposable instance, revision and device session.
use app_depot_core::api::{
    ApiClient,
    user_data::{Entry, Environment, InventoryKey, Publication, Stream, Upload},
};
use sha2::{Digest, Sha256};
use uuid::Uuid;

#[test]
#[ignore = "requires an explicitly configured isolated loopback UserDataManifestV2 fixture"]
fn isolated_device_stream() {
    let env = |key: &str| std::env::var(key).unwrap();
    let origin = env("APP_DEPOT_TEST_CLOUD_ORIGIN");
    assert_eq!(
        url::Url::parse(&origin).unwrap().host_str(),
        Some("127.0.0.1")
    );
    let app = env("APP_DEPOT_TEST_CLOUD_APP");
    let client = ApiClient::new(&origin, Some(env("APP_DEPOT_TEST_CLOUD_SESSION")), false).unwrap();
    let server = env("APP_DEPOT_TEST_CLOUD_SERVER").parse().unwrap();
    let user = env("APP_DEPOT_TEST_CLOUD_USER").parse().unwrap();
    let store = client.user_data(server, user).unwrap();
    let env = Environment {
        target_platform: "linux/x86_64".into(),
        release_id: env("APP_DEPOT_TEST_CLOUD_RELEASE"),
        host_platform: "linux/x86_64".into(),
        runtime: "native".into(),
    };
    let decl = store.declaration(&app, &env).unwrap();
    let plan = decl["groups"]
        .as_array()
        .unwrap()
        .iter()
        .find(|v| v["groupId"] == "progress")
        .unwrap();
    let scope = plan["scopeDigest"].as_str().unwrap();
    let stream = Stream {
        app: &app,
        group: "progress",
        format: "data",
    };
    store
        .grant(&app, stream.group, "linux", &env, scope, true)
        .unwrap();
    assert!(store.head(&stream).unwrap()["head"].is_null());
    let name = InventoryKey {
        source: "slots".into(),
        key: "Save42.usa".into(),
    };
    let publish = |bytes: &[u8], base: Option<String>| {
        let entry = Entry {
            name: name.clone(),
            sha256: format!("{:x}", Sha256::digest(bytes)),
            size: bytes.len() as u64,
        };
        let request = Upload {
            env: env.clone(),
            scope_digest: scope.into(),
            base_revision: base,
            inventory: vec![entry.clone()],
            deleted: vec![],
        };
        let key = Uuid::new_v4();
        let prepared = store.prepare(&stream, key, &request).unwrap();
        assert_eq!(
            store.prepare(&stream, key, &request).unwrap().upload_id,
            prepared.upload_id
        );
        for i in prepared.missing {
            store
                .send_entry(&stream, &prepared.upload_id, i, &entry, bytes)
                .unwrap();
        }
        (store.commit(&stream, &prepared.upload_id).unwrap(), entry)
    };
    let (
        Publication::Published {
            revision_id: first, ..
        },
        entry,
    ) = publish(b"test slot", None)
    else {
        panic!("first revision")
    };
    assert_eq!(
        store.content(&stream, &first, 0, &entry).unwrap(),
        b"test slot"
    );
    assert!(matches!(
        publish(b"test slot", Some(first.clone())).0,
        Publication::Unchanged { .. }
    ));
    let (
        Publication::Published {
            revision_id: second,
            ..
        },
        _,
    ) = publish(b"another slot", Some(first.clone()))
    else {
        panic!("second revision")
    };
    let (
        Publication::Conflict {
            revision_id: alt,
            previous_head,
        },
        _,
    ) = publish(b"offline slot", Some(first.clone()))
    else {
        panic!("alternative")
    };
    assert_eq!(previous_head, second);
    let key = Uuid::new_v4();
    let decision = store
        .decide(&stream, key, &second, &alt, "useAlternative")
        .unwrap();
    assert_eq!(
        decision,
        store
            .decide(&stream, key, &second, &alt, "useAlternative")
            .unwrap()
    );
    let head = decision["revisionId"].as_str().unwrap();
    assert!(
        store
            .decide(&stream, Uuid::new_v4(), &second, &first, "restore")
            .is_err()
    );
    let restored = store
        .decide(&stream, Uuid::new_v4(), head, &first, "restore")
        .unwrap();
    assert_eq!(
        store
            .content(&stream, restored["revisionId"].as_str().unwrap(), 0, &entry)
            .unwrap(),
        b"test slot"
    );
    let deletion = Upload {
        env,
        scope_digest: scope.into(),
        base_revision: Some(restored["revisionId"].as_str().unwrap().into()),
        inventory: vec![],
        deleted: vec![name],
    };
    let up = store.prepare(&stream, Uuid::new_v4(), &deletion).unwrap();
    let Publication::Published { revision_id, .. } = store.commit(&stream, &up.upload_id).unwrap()
    else {
        panic!("explicit deletion")
    };
    assert_eq!(
        store.revision(&stream, &revision_id).unwrap()["deleted"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
}
