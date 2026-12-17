use leep_core::{api::*, memory::*, ChangesetId, DerivedRow};
use std::{collections::HashMap, path::Path, sync::Arc};
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let a: Vec<String> = std::env::args().collect();
    let v: serde_json::Value = serde_json::from_slice(&std::fs::read(&a[2])?)?;
    let repo = leep_derive::Repo::new(
        Arc::new(MemoryBlobStore::new()),
        Arc::new(MemoryMetaStore::new()),
    );
    let git = Path::new(&a[1]);
    let s = |v: &serde_json::Value| v.as_str().unwrap().to_string();
    let mut id: HashMap<String, ChangesetId> = HashMap::new();
    let opts = leep_git::ImportOptions::default();
    let mut want: Vec<String> = v["merges"].as_array().unwrap().iter().map(s).collect();
    for p in v["pairs"].as_array().unwrap() {
        want.push(s(&p[0]));
        want.extend(p[2].as_array().unwrap().iter().map(s));
    }
    for c in want {
        if !id.contains_key(&c) {
            let r = leep_git::import(&repo, git, &c, &opts).await?;
            id.insert(c, r.head.unwrap());
        }
    }
    for rule in [false, true] {
        if rule {
            for p in v["pairs"].as_array().unwrap() {
                let ids: Vec<u8> = p[2]
                    .as_array()
                    .unwrap()
                    .iter()
                    .flat_map(|c| id[&s(c)].0 .0)
                    .collect();
                repo.meta()
                    .put_derived_many(&[DerivedRow::new(
                        "squash-of-v1",
                        id[&s(&p[0])].0,
                        ids.into(),
                    )])
                    .await?;
            }
        }
        println!("== rule {rule}");
        let (mut bad, mut files, mut same) = (0, 0, 0);
        for m in v["merges"].as_array().unwrap() {
            let mid = id[&s(m)];
            let cs = repo.get_changeset(mid).await?;
            let bases = repo.merge_bases(cs.parents[0], cs.parents[1]).await?.len();
            let req = MergeRequest {
                parents: [cs.parents[0], cs.parents[1]],
                message: "m".into(),
                authorship: Authorship {
                    author: "t".into(),
                    timestamp: Some(1),
                },
                extra: Default::default(),
            };
            match repo.merge(req).await? {
                MergeResponse::Merged { id } => {
                    let d: Vec<_> = repo
                        .diff(Some(mid), id, "")
                        .await?
                        .into_iter()
                        .map(|e| e.path.to_string())
                        .collect();
                    same += d.is_empty() as usize;
                    println!(
                        "{} bases {bases} clean, differs from made in {d:?}",
                        &s(m)[..9]
                    );
                }
                MergeResponse::Conflicts { conflicts, .. } => {
                    bad += 1;
                    files += conflicts.len();
                    println!(
                        "{} bases {bases} CONFLICTS {:?}",
                        &s(m)[..9],
                        conflicts
                            .iter()
                            .map(|c| c.path.as_str())
                            .collect::<Vec<_>>()
                    );
                }
            }
        }
        println!("conflicted {bad}, files {files}, same tree as made {same}");
    }
    Ok(())
}
