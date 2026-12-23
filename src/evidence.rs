use ignore::{DirEntry, WalkBuilder};
use std::fs::File;
use std::io::Read;
use std::path::Path;

pub(crate) fn visible(entry: &DirEntry) -> bool {
    !entry.path_is_symlink() && visible_name(&entry.file_name().to_string_lossy())
}

pub(crate) fn visible_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    !name.starts_with('.')
        && !matches!(
            name.as_str(),
            "node_modules" | "target" | "vendor" | "bin" | "obj" | "dist" | "build" | "venv"
        )
        && !["secret", "credential", "password", "id_rsa", "id_ed25519"]
            .iter()
            .any(|s| name.contains(s))
        && !matches!(
            name.rsplit('.').next(),
            Some("pem" | "key" | "env" | "p12" | "pfx")
        )
}

enum Scope {
    Documentation,
    Any,
    Declaration,
}

pub fn snippets(root: &Path, query: &str, include_source: bool) -> String {
    let mut hits = vec![];
    search(
        root,
        query,
        if include_source {
            Scope::Any
        } else {
            Scope::Documentation
        },
        |path, line, excerpt| hits.push(format!("{}:{line}: {excerpt}", path.display())),
    );
    hits.join("\n")
}

pub(crate) fn documentation(root: &Path, query: &str) -> Vec<(String, u32)> {
    let mut hits = vec![];
    search(root, query, Scope::Documentation, |path, line, _| {
        hits.push((path.to_string_lossy().replace('\\', "/"), line as u32));
    });
    hits
}

pub fn preview(root: &Path, query: &str) -> String {
    if !query.starts_with(|c: char| c.is_alphabetic() || c == '_')
        || !query.chars().all(|c| c.is_alphanumeric() || c == '_')
    {
        return String::new();
    }
    search(root, query, Scope::Declaration, |_, _, _| {})
}

// Only a candidate for a textual preview. Never create graph edges from this.
fn declaration(line: &str, query: &str) -> bool {
    let Some((at, _)) = line.match_indices(query).find(|(i, _)| {
        line[..*i].ends_with(char::is_whitespace)
            && !line[*i + query.len()..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
    }) else {
        return false;
    };
    let prefix = &line[..at];
    if prefix.contains(['/', '#', '=', ';', '"', '\'', '`']) {
        return false;
    }
    let tail = line[at + query.len()..].trim_start();
    match prefix.split_whitespace().next_back() {
        Some("class" | "struct" | "interface" | "enum" | "record" | "trait" | "type") => true,
        Some("const" | "let" | "var") => tail.starts_with(['=', ':']),
        None | Some("return" | "new" | "await" | "yield" | "throw") => false,
        _ => {
            tail.starts_with(['(', '<'])
                && (!prefix.contains('(') || prefix.trim_start().starts_with("func "))
        }
    }
}

fn archived(path: &Path) -> bool {
    let stem = path
        .file_stem()
        .unwrap_or_default()
        .to_string_lossy()
        .to_ascii_lowercase();
    let version = stem
        .rsplit(['-', '_'])
        .next()
        .unwrap_or_default()
        .trim_start_matches('v');
    let versioned = version.contains('.')
        && version
            .split('.')
            .all(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()));
    versioned
        || matches!(stem.as_str(), "changelog" | "history" | "releases")
        || path
            .ancestors()
            .skip(1)
            .filter_map(Path::file_name)
            .any(|p| {
                matches!(
                    p.to_string_lossy().to_ascii_lowercase().as_str(),
                    "archive" | "archives" | "legacy" | "history"
                )
            })
}

fn best_match<'a>(text: &'a str, query: &str) -> Option<(bool, usize, &'a str, usize)> {
    let word = |c: char| c.is_alphanumeric() || c == '_';
    let mut partial = None;
    for (i, line) in text.lines().enumerate() {
        for (at, _) in line.match_indices(query) {
            if !(query.starts_with(word) && line[..at].ends_with(word)
                || query.ends_with(word) && line[at + query.len()..].starts_with(word))
            {
                return Some((false, i, line, at));
            }
            partial.get_or_insert((true, i, line, at));
        }
    }
    partial
}

fn search(
    root: &Path,
    query: &str,
    scope: Scope,
    mut hit: impl FnMut(&Path, usize, &str),
) -> String {
    let query = query.trim();
    if query.is_empty() {
        return String::new();
    }

    let mut files = Vec::new();
    for entry in WalkBuilder::new(root)
        .require_git(false)
        .filter_entry(visible)
        .build()
        .flatten()
        .take(30_000)
    {
        if !entry.file_type().is_some_and(|kind| kind.is_file()) {
            continue;
        }
        let path = entry.into_path();
        let ext = path
            .extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_ascii_lowercase();
        let doc = matches!(
            ext.as_str(),
            "md" | "mdx" | "markdown" | "rst" | "adoc" | "asciidoc"
        );
        if match scope {
            Scope::Documentation => doc,
            Scope::Any => true,
            Scope::Declaration => !doc,
        } {
            let rank = if doc {
                u8::from(archived(path.strip_prefix(root).unwrap()))
            } else {
                2
            };
            files.push((rank, path));
        }
    }
    files.sort_unstable();
    let finder = memchr::memmem::Finder::new(query);
    let mut remaining = 16 * 1024 * 1024;
    let mut bytes = Vec::new();
    let mut hits: Vec<(u8, bool, std::path::PathBuf, usize, String)> = Vec::new();
    for (rank, path) in files {
        if remaining == 0 || (hits.len() == 5 && (hits[4].0 < rank || !hits[4].1)) {
            break;
        }
        if matches!(scope, Scope::Declaration) && !crate::flows::plain(root, &path) {
            continue;
        }
        let Ok(file) = File::open(&path) else {
            continue;
        };
        bytes.clear();
        let read = file.take(remaining.min(512 * 1024)).read_to_end(&mut bytes);
        remaining -= bytes.len() as u64;
        if read.is_err() || bytes.contains(&0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        // Most files contain no match. Avoid constructing a searcher per line.
        if finder.find(text.as_bytes()).is_none() {
            continue;
        }
        if matches!(scope, Scope::Declaration) {
            if let Some(i) = text.lines().position(|line| declaration(line, query)) {
                let relative = path.strip_prefix(root).unwrap().display();
                let excerpt = text
                    .lines()
                    .skip(i)
                    .take(10)
                    .map(|s| &s[..s.floor_char_boundary(240)])
                    .collect::<Vec<_>>()
                    .join("\n");
                return format!("{relative}:{}\n{excerpt}", i + 1);
            }
            continue;
        }
        if let Some((partial, i, line, at)) = best_match(&text, query) {
            let start = line.floor_char_boundary(at.saturating_sub(60));
            let end = line.floor_char_boundary(at + 200);
            hits.push((
                rank,
                partial,
                path,
                i + 1,
                line[start..end].trim().to_owned(),
            ));
            hits.sort_by_key(|(rank, partial, ..)| (*rank, *partial));
            hits.truncate(5);
        }
    }
    for (_, _, path, line, excerpt) in hits {
        hit(path.strip_prefix(root).unwrap(), line, &excerpt);
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn preview_only_uses_visible_source_declarations() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join(".gitignore"), "hidden.rs\n").unwrap();
        for path in ["hidden.rs", "a.md", "b.secret.ts", "c.key"] {
            fs::write(root.join(path), "fn Pay() { blocked(); }").unwrap();
        }
        fs::write(
            root.join("d.rs"),
            "// fn Pay()\nfn PrePay() {}\nfn Pay_extra() {}\nreturn Pay(x);\n",
        )
        .unwrap();
        assert!(preview(root, "Pay").is_empty());
        for line in [
            "public bool Pay(User u)",
            "pub fn Pay(x:i32)",
            "async def Pay(x):",
            "func Pay(x int)",
            "export const Pay = (x) =>",
        ] {
            fs::write(root.join("z.src"), format!("\n{line}\n    compute();")).unwrap();
            let result = preview(root, "Pay");
            assert!(
                result.contains("z.src:2") && result.contains("compute()"),
                "{result}"
            );
        }
        assert!(preview(root, "Pay =").is_empty());
        fs::write(root.join("z.src"), "def f(x): return x").unwrap();
        assert!(preview(root, "f").contains("def f(x)"));
    }

    #[test]
    fn current_guides_and_identifiers_precede_archives_and_substrings() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::create_dir(root.join("archive")).unwrap();
        for i in 1..=6 {
            fs::write(root.join(format!("BENCH-{i}.0.md")), "graph()").unwrap();
        }
        fs::write(root.join("archive/history.md"), "graph()").unwrap();
        fs::write(root.join("a.md"), "graphical").unwrap();
        fs::write(root.join("README.md"), "graphpaper\nsee graph()").unwrap();
        fs::write(root.join("z.rst"), "graph()").unwrap();
        let hits = snippets(root, "graph", false);
        assert!(
            hits.starts_with("README.md:2: see graph()\nz.rst:1: graph()\na.md:"),
            "{hits}"
        );
        assert_eq!(hits.lines().count(), 5);
    }

    #[test]
    fn document_search_keeps_utf8_boundaries_and_lossy_matches() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        let mut bytes = "поиск_далее\r\nнет\r\nпоиск()".as_bytes().to_vec();
        bytes.extend_from_slice(b"\ninvalid\xff");
        fs::write(root.join("guide.md"), bytes).unwrap();
        let docs = |q| snippets(root, q, false);
        assert_eq!(docs("поиск"), "guide.md:3: поиск()");
        assert_eq!(docs("invalid�"), "guide.md:4: invalid�");
        assert!(docs("нет\r\nпоиск").is_empty());
        assert!(docs("unrelated").is_empty());
    }

    #[test]
    fn documentation_first_then_optional_source() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join("a.razor"), "@code { void Save() {} }").unwrap();
        fs::write(
            root.join("guide.MD"),
            "# Ввод\nSave() сохраняет текст.\nПодробнее",
        )
        .unwrap();
        let docs = snippets(root, "Save()", false);
        assert_eq!(docs, "guide.MD:2: Save() сохраняет текст.");
        assert_eq!(
            snippets(root, "Save()", true),
            format!("{docs}\na.razor:1: @code {{ void Save() {{}} }}")
        );
        assert!(snippets(root, "  ", true).is_empty());
    }

    #[test]
    fn protects_ignored_files_and_bounds_utf8_output() {
        let project = tempfile::tempdir().unwrap();
        let root = project.path();
        fs::write(root.join(".gitignore"), "private.md\n").unwrap();
        for path in ["private.md", ".hidden.md", "secrets.json", "key.pem"] {
            fs::write(root.join(path), "Lookup forbidden").unwrap();
        }
        fs::create_dir(root.join("target")).unwrap();
        fs::write(root.join("target/generated.md"), "Lookup forbidden").unwrap();
        let line = format!("{}Lookup\n", "я".repeat(900));
        fs::write(root.join("plan.rst"), line.repeat(50)).unwrap();
        let result = snippets(root, "Lookup", true);
        assert!(result.contains("Lookup"));
        assert!(!result.contains("forbidden"));
        assert!(result.chars().count() < 2000);
    }
}
