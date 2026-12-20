//! An error about a store URL never shows the password in it: the URL is
//! printed through `leep_core::redact::url`, and the driver's own errors for
//! a bad port or a bad option do not repeat the URL. (A closed port and an
//! unknown host were checked by hand too; the pool retries a refused
//! connection for 30 seconds and a DNS lookup can take a minute on a CI
//! runner, so they are not run here.)

use leep_meta::SchemaMode;

const SECRET: &str = "SENTINELpw";

fn clean<T>(what: &str, r: leep_core::Result<T>) -> String {
    let e = match r {
        Ok(_) => panic!("{what}: opened"),
        Err(e) => e.to_string(),
    };
    assert!(!e.contains(SECRET), "{what}: {e}");
    e
}

#[tokio::test]
async fn unsupported_urls_are_named_without_their_password() {
    let url = format!("mysql://leep:{SECRET}@db.internal/leep?password={SECRET}");
    let e = clean("open", leep_meta::open_meta_store(&url).await);
    assert!(
        e.contains("mysql://***@db.internal/leep?password=***"),
        "{e}"
    );
    clean("migrate", leep_meta::migrate_meta_store(&url, true).await);
    clean("analyze", leep_meta::analyze_meta_store(&url).await);
    clean("storage facts", leep_meta::space::storage_facts(&url).await);
    clean(
        "vacuum",
        leep_meta::space::vacuum_analyze_derived(&url).await,
    );
    clean("sizes", leep_meta::space::logical_sizes(&url).await);
    let feature = leep_meta::features::has_store_feature(&url, SchemaMode::RequireCurrent, "x");
    clean("feature", feature.await);
}

#[tokio::test]
async fn postgres_connect_errors_do_not_repeat_the_url() {
    for url in [
        format!("postgres://leep:{SECRET}@127.0.0.1:99999/leep"),
        format!("postgres://leep:{SECRET}@127.0.0.1:1/leep?sslmode=nonsense"),
    ] {
        let r = tokio::time::timeout(
            std::time::Duration::from_secs(60),
            leep_meta::open_meta_store(&url),
        )
        .await
        .expect("connecting gives up within a minute");
        clean(&url, r);
    }
}
