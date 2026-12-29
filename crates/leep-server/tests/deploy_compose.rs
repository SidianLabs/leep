//! `deploy/docker-compose.yml`: every service comes back after a reboot of
//! the host or a restart of Docker. `depends_on` orders only `up`, so a
//! service without a `restart` policy stays down then, and those that need
//! it with it.

use std::collections::BTreeMap;
use std::path::Path;

/// Each service of a compose file laid out as ours is, and its `restart`.
/// A line reader, as no crate here reads YAML.
fn restarts(text: &str) -> BTreeMap<String, Option<String>> {
    let mut out = BTreeMap::new();
    let mut inside = false;
    let mut service = String::new();
    for line in text.lines() {
        let line = line.split(" #").next().unwrap().trim_end();
        let key = line.trim_start();
        if key.is_empty() || key.starts_with('#') {
            continue;
        }
        match line.len() - key.len() {
            0 => inside = line == "services:",
            2 if inside => {
                service = key.strip_suffix(':').expect(key).to_string();
                out.insert(service.clone(), None);
            }
            4 if inside => {
                if let Some(v) = key.strip_prefix("restart:") {
                    out.insert(service.clone(), Some(v.trim().to_string()));
                }
            }
            _ => {}
        }
    }
    out
}

#[test]
fn every_service_of_the_compose_file_restarts() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../deploy/docker-compose.yml");
    let services = restarts(&std::fs::read_to_string(path).unwrap());
    let names: Vec<&str> = services.keys().map(String::as_str).collect();
    assert_eq!(names, ["leep-server", "postgres"]);
    for (name, restart) in &services {
        assert_eq!(restart.as_deref(), Some("unless-stopped"), "{name}");
    }
}

#[test]
fn a_service_without_a_policy_is_found() {
    let got = restarts(
        "services:\n  a:\n    image: x # restart: no\n  b:\n    restart: always\n\
         volumes:\n  c:\n    restart: always\n",
    );
    assert_eq!(
        got,
        BTreeMap::from([
            ("a".to_string(), None),
            ("b".to_string(), Some("always".to_string()))
        ])
    );
}
