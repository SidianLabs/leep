//! A deterministic repository-shaped tree: files spread over folders of
//! realistic depth (most 3 to 6 deep, a long tail to 12), source-like text
//! with log-normal sizes, a few empty files and a few larger binary ones.

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::PathBuf;

use anyhow::{bail, Result};
use serde::Serialize;

use super::Rng;

#[derive(clap::Args)]
pub struct Args {
    /// Directory to write into; must not exist or be empty.
    #[arg(long)]
    dir: PathBuf,
    #[arg(long, default_value_t = 100_000)]
    files: usize,
    #[arg(long, default_value_t = 1)]
    seed: u64,
    /// Median size of a text file in bytes (log-normal).
    #[arg(long, default_value_t = 2500.0)]
    median_bytes: f64,
    /// Sigma of the log-normal size distribution.
    #[arg(long, default_value_t = 1.2)]
    sigma: f64,
    /// Share of binary (incompressible) files, 20 KB to 1 MB.
    #[arg(long, default_value_t = 0.005)]
    binary_share: f64,
}

/// Share of files at each folder depth (index = folders above the file).
const DEPTH_WEIGHTS: [f64; 13] = [
    1.0, 4.0, 12.0, 20.0, 22.0, 18.0, 11.0, 6.0, 3.0, 1.5, 0.8, 0.4, 0.3,
];
/// Mean files per folder, roughly: a new folder starts with this inverse
/// probability.
const NEW_DIR_ONE_IN: u64 = 14;
const TEXT_EXT: [&str; 8] = ["rs", "py", "ts", "go", "md", "json", "toml", "txt"];
const BIN_EXT: [&str; 3] = ["png", "bin", "woff2"];

#[derive(Serialize, Default)]
struct Summary {
    files: usize,
    bytes: u64,
    folders: usize,
    empty_files: usize,
    binary_files: usize,
    binary_bytes: u64,
    largest_file: u64,
    median_file: u64,
    files_by_depth: BTreeMap<usize, usize>,
}

struct Dirs {
    paths: Vec<String>,
    by_depth: Vec<Vec<usize>>,
    names: HashSet<String>,
}

impl Dirs {
    /// A folder `depth` deep: usually a recent existing one, sometimes new.
    fn pick(&mut self, rng: &mut Rng, depth: usize, words: &[String]) -> usize {
        if depth == 0 {
            return 0;
        }
        let have = self.by_depth[depth].len();
        if have > 0 && rng.below(NEW_DIR_ONE_IN) != 0 {
            let list = &self.by_depth[depth];
            // Locality: work clusters in the folders made most recently.
            return if rng.below(10) < 7 {
                list[have - 1 - rng.below(have.min(6) as u64) as usize]
            } else {
                list[rng.below(have as u64) as usize]
            };
        }
        let parent = self.pick(rng, depth - 1, words);
        loop {
            let w = &words[rng.below(words.len() as u64) as usize];
            let name = if rng.below(4) == 0 {
                format!("{w}_{}", rng.below(100))
            } else {
                w.clone()
            };
            let path = if parent == 0 {
                name
            } else {
                format!("{}/{name}", self.paths[parent])
            };
            if self.names.insert(path.clone()) {
                self.paths.push(path);
                self.by_depth[depth].push(self.paths.len() - 1);
                return self.paths.len() - 1;
            }
        }
    }
}

fn vocabulary(rng: &mut Rng) -> Vec<String> {
    const SYL: [&str; 24] = [
        "ka", "lo", "mi", "ne", "ru", "ta", "so", "vi", "de", "po", "ar", "en", "il", "or", "ux",
        "be", "ch", "st", "tr", "qu", "ze", "fa", "gi", "ho",
    ];
    (0..600)
        .map(|_| {
            let n = 1 + rng.below(3);
            (0..n)
                .map(|_| SYL[rng.below(SYL.len() as u64) as usize])
                .collect()
        })
        .collect()
}

fn text(rng: &mut Rng, words: &[String], size: usize) -> Vec<u8> {
    const PUNCT: [&str; 8] = [" = ", "(", ");", ".", ", ", " {", "}", " -> "];
    let mut out = Vec::with_capacity(size + 80);
    while out.len() < size {
        let indent = 4 * rng.below(4) as usize;
        out.extend(std::iter::repeat_n(b' ', indent));
        for _ in 0..(2 + rng.below(9)) {
            out.extend_from_slice(words[rng.below(words.len() as u64) as usize].as_bytes());
            if rng.below(3) == 0 {
                out.extend_from_slice(PUNCT[rng.below(PUNCT.len() as u64) as usize].as_bytes());
            } else {
                out.push(b' ');
            }
        }
        out.push(b'\n');
    }
    out.truncate(size);
    out
}

pub fn run(a: Args) -> Result<()> {
    if a.dir.exists() && fs::read_dir(&a.dir)?.next().is_some() {
        bail!("{} is not empty", a.dir.display());
    }
    fs::create_dir_all(&a.dir)?;
    let mut rng = Rng::new(a.seed);
    let words = vocabulary(&mut rng);
    let mut dirs = Dirs {
        paths: vec![String::new()],
        by_depth: vec![vec![0]; DEPTH_WEIGHTS.len()],
        names: HashSet::new(),
    };
    for d in dirs.by_depth.iter_mut().skip(1) {
        d.clear();
    }
    let total_w: f64 = DEPTH_WEIGHTS.iter().sum();
    let mut taken = HashSet::new();
    let mut sizes = Vec::with_capacity(a.files);
    let mut s = Summary::default();
    let mut made = HashSet::new();
    while s.files < a.files {
        let mut x = rng.unit() * total_w;
        let mut depth = 0;
        while depth + 1 < DEPTH_WEIGHTS.len() && x >= DEPTH_WEIGHTS[depth] {
            x -= DEPTH_WEIGHTS[depth];
            depth += 1;
        }
        let dir = dirs.pick(&mut rng, depth, &words);
        let binary = rng.unit() < a.binary_share;
        let ext = if binary {
            BIN_EXT[rng.below(BIN_EXT.len() as u64) as usize]
        } else {
            TEXT_EXT[rng.below(TEXT_EXT.len() as u64) as usize]
        };
        let stem = &words[rng.below(words.len() as u64) as usize];
        let base = if dir == 0 {
            String::new()
        } else {
            format!("{}/", dirs.paths[dir])
        };
        let mut path = format!("{base}{stem}.{ext}");
        let mut n = 1;
        while dirs.names.contains(&path) || !taken.insert(path.clone()) {
            n += 1;
            path = format!("{base}{stem}{n}.{ext}");
        }
        let data = if binary {
            let size = 20_000 + rng.below(1_000_000) as usize;
            let mut v = Vec::with_capacity(size + 8);
            while v.len() < size {
                v.extend_from_slice(&rng.next().to_le_bytes());
            }
            v.truncate(size);
            s.binary_files += 1;
            s.binary_bytes += size as u64;
            v
        } else if rng.below(100) == 0 {
            s.empty_files += 1;
            Vec::new()
        } else {
            let size = (a.median_bytes * (a.sigma * rng.normal()).exp()).min(2e6) as usize;
            text(&mut rng, &words, size.max(1))
        };
        if dir != 0 && made.insert(dir) {
            fs::create_dir_all(a.dir.join(&dirs.paths[dir]))?;
        }
        let mut f = fs::File::create(a.dir.join(&path))?;
        f.write_all(&data)?;
        s.files += 1;
        s.bytes += data.len() as u64;
        s.largest_file = s.largest_file.max(data.len() as u64);
        *s.files_by_depth.entry(depth).or_default() += 1;
        sizes.push(data.len() as u64);
    }
    sizes.sort_unstable();
    s.median_file = sizes[sizes.len() / 2];
    s.folders = dirs.paths.len() - 1;
    println!("{}", serde_json::to_string(&s)?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &std::path::Path) -> Vec<(String, Vec<u8>)> {
        run(Args {
            dir: dir.to_path_buf(),
            files: 300,
            seed: 7,
            median_bytes: 500.0,
            sigma: 1.0,
            binary_share: 0.02,
        })
        .unwrap();
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let p = e.unwrap().path();
                if p.is_dir() {
                    stack.push(p);
                } else {
                    let rel = p.strip_prefix(dir).unwrap().to_string_lossy().into_owned();
                    out.push((rel, fs::read(&p).unwrap()));
                }
            }
        }
        out.sort();
        out
    }

    #[test]
    fn the_same_seed_writes_the_same_tree() {
        let base = std::env::temp_dir().join(format!("leep-scale-tree-{}", std::process::id()));
        let a = write(&base.join("a"));
        let b = write(&base.join("b"));
        fs::remove_dir_all(&base).unwrap();
        assert_eq!(a.len(), 300);
        assert!(
            a.iter().any(|(p, _)| p.matches('/').count() >= 3),
            "some depth"
        );
        assert_eq!(a, b);
    }
}
