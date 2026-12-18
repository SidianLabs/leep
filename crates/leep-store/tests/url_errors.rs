//! An error about a blob store URL never shows the credential in it.

const SECRET: &str = "SENTINELpw";

fn clean<T>(what: &str, r: leep_core::Result<T>) -> String {
    let e = match r {
        Ok(_) => panic!("{what}: opened"),
        Err(e) => e.to_string(),
    };
    assert!(!e.contains(SECRET), "{what}: {e}");
    e
}

#[test]
fn bad_blob_urls_are_named_without_their_credential() {
    let unsupported = format!("gs://key:{SECRET}@bucket/x?token={SECRET}");
    let e = clean("open", leep_store::open_blob_store(&unsupported));
    assert!(e.contains("gs://***@bucket/x?token=***"), "{e}");
    clean("packs", leep_store::open_pack_files(&unsupported));
    clean(
        "no bucket",
        leep_store::open_blob_store(&format!("s3://key:{SECRET}@/x")),
    );
    clean(
        "bad port",
        leep_store::open_blob_store(&format!("s3://key:{SECRET}@bucket:99999/x")),
    );
    clean(
        "s3 option",
        leep_store::open_blob_store(&format!("s3://bucket?secret_access_key={SECRET}")),
    );
}
