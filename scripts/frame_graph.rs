//! Standalone reader for PROJECT_GRAPH.md. Takes no dependency on the application.
use std::{collections::BTreeSet, env, fs, path::Path, process::Command};

fn locate(reference: &str) -> Result<String, String> {
    let (path, anchor) = reference.split_once('#').unwrap_or((reference, ""));
    let file = Path::new(path);
    let root = Path::new(".").canonicalize().map_err(|e| e.to_string())?;
    if !file.is_file() || !file.canonicalize().is_ok_and(|p| p.starts_with(root)) {
        return Err(format!("missing or external file: {path}"));
    }
    if anchor.is_empty() {
        return Ok(path.to_string());
    }
    let text = fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?;
    let mut hits = text.lines().enumerate().filter(|(_, s)| s.contains(anchor));
    match (hits.next(), hits.next()) {
        (Some((i, _)), None) => Ok(format!("{path}:{}  {anchor}", i + 1)),
        (None, _) => Err(format!("missing {reference}")),
        _ => Err(format!("ambiguous {reference}")),
    }
}

fn check_sources(mapped: &BTreeSet<&str>, filters: &BTreeSet<&str>) -> Result<usize, String> {
    let files = Command::new("git")
        .args([
            "ls-files",
            "-co",
            "--exclude-standard",
            "-z",
            "--",
            "src",
            "tests",
        ])
        .output()
        .map_err(|e| e.to_string())?;
    if !files.status.success() {
        return Err(String::from_utf8_lossy(&files.stderr).into_owned());
    }
    let paths = String::from_utf8(files.stdout).map_err(|e| e.to_string())?;
    let mut tests = Vec::new();
    let mut count = 0;
    for file in paths
        .split('\0')
        .filter(|p| p.ends_with(".rs") || p.ends_with(".slint"))
    {
        if !mapped.contains(file) {
            return Err(format!("unmapped file: {file}"));
        }
        count += 1;
        if file.ends_with(".rs") {
            let code = fs::read_to_string(file).map_err(|e| format!("{file}: {e}"))?;
            for block in code.split("#[test]").skip(1) {
                if let Some((_, rest)) = block.split_once("fn ")
                    && let Some((name, _)) = rest.split_once('(')
                {
                    tests.push(name.to_owned());
                }
            }
        }
    }
    for &filter in filters {
        if filter.is_empty() || !tests.iter().any(|t| t.contains(filter)) {
            return Err(format!("no test matching {filter}"));
        }
    }
    Ok(count)
}

fn main() -> Result<(), String> {
    let text = fs::read_to_string("PROJECT_GRAPH.md").map_err(|e| e.to_string())?;
    let mut routes = Vec::new();
    for line in text.lines().filter(|s| s.starts_with("| `")) {
        let cols = line
            .trim_matches('|')
            .split('|')
            .map(str::trim)
            .collect::<Vec<_>>();
        let [key, title, chain, filter] = cols.as_slice() else {
            return Err(format!("expected four graph columns: {line}"));
        };
        routes.push([
            key.trim_matches('`'),
            *title,
            *chain,
            filter.trim_matches('`'),
        ]);
    }
    if routes.is_empty() {
        return Err("empty project graph".into());
    }
    let query = env::args()
        .skip(1)
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase();
    let check = query == "--check";
    if query.is_empty() {
        println!(
            "{}",
            routes.iter().map(|r| r[0]).collect::<Vec<_>>().join(" ")
        );
        return Ok(());
    }
    if !check {
        if let Some(&row) = routes.iter().find(|r| r[0] == query) {
            routes = vec![row];
        } else {
            routes.retain(|row| row.iter().any(|s| s.to_lowercase().contains(&query)));
        }
        if routes.is_empty() {
            return Err("no match; run git frame for keys".into());
        }
        if routes.len() > 4 {
            for [key, title, ..] in routes {
                println!("{key} · {title}");
            }
            return Ok(());
        }
    }
    let mut keys = BTreeSet::new();
    let mut files = BTreeSet::new();
    let mut filters = BTreeSet::new();
    let mut errors = Vec::new();
    for [key, title, chain, filter] in routes {
        if !check {
            println!("{key} · {title}");
        }
        if !keys.insert(key) {
            return Err(format!("duplicate key: {key}"));
        }
        filters.insert(filter);
        for reference in chain.split(" → ") {
            let reference = reference.trim_matches('`');
            files.insert(reference.split('#').next().unwrap());
            match locate(reference) {
                Ok(hit) if !check => println!("{hit}"),
                Ok(_) => (),
                Err(e) => errors.push(format!("{key}: {e}")),
            }
        }
        if !check {
            println!("cargo test --frozen -q {filter}");
        }
    }
    if !errors.is_empty() {
        return Err(errors.join(", "));
    }
    if check {
        let n = check_sources(&files, &filters)?;
        println!(
            "OK: {} routes, {n} source files, {} test filters",
            keys.len(),
            filters.len()
        );
    }
    Ok(())
}
