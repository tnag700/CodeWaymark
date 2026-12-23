use std::collections::{
    HashMap,
    hash_map::Entry::{Occupied, Vacant},
};

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Entry {
    pub path: String,
    pub oid: String,
    pub size: u64,
    pub executable: bool,
}

/// Accept the complete output of git ls-tree -rzl --full-tree, or reject the whole snapshot.
pub(super) fn parse(data: &[u8]) -> Result<Vec<Entry>, String> {
    let listing = std::str::from_utf8(data).map_err(|e| {
        format!(
            "git ls-tree вернул неверный UTF-8 по смещению {}",
            e.valid_up_to()
        )
    })?;
    if !listing.is_empty() && !listing.ends_with('\0') {
        return Err("Вывод git ls-tree оборван, нет завершающего NUL".into());
    }

    let mut paths = Paths::default();
    let mut entries = Vec::new();
    for (index, record) in listing.split_terminator('\0').enumerate() {
        let (header, path) = record
            .split_once('\t')
            .ok_or_else(|| format!("Повреждена запись {} в git ls-tree", index + 1))?;
        paths.insert(path)?;
        entries.push(parse_entry(header, path)?);
    }
    Ok(entries)
}

fn parse_entry(header: &str, path: &str) -> Result<Entry, String> {
    let mut parts = header.splitn(4, ' ');
    let (Some(mode), Some(kind), Some(oid), Some(size)) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err(format!("Неполная запись git ls-tree для {path:?}"));
    };
    let executable = match (mode, kind) {
        ("100644", "blob") => false,
        ("100755", "blob") => true,
        ("120000", _) => {
            return Err(format!(
                "Символьная ссылка {path:?} не поддерживается. Снимок не опубликован."
            ));
        }
        ("160000", _) => {
            return Err(format!(
                "Содержимое подмодуля {path:?} не загружено. Снимок не опубликован."
            ));
        }
        _ => {
            return Err(format!(
                "Неподдерживаемая запись Git {mode:?} {kind:?} для {path:?}"
            ));
        }
    };
    if !matches!(oid.len(), 40 | 64)
        || !oid.bytes().all(|b| b.is_ascii_hexdigit())
        || oid.bytes().all(|b| b == b'0')
    {
        return Err(format!("Неверный идентификатор объекта Git для {path:?}"));
    }
    let size = size.trim_start_matches(' ');
    let size = size
        .parse::<u64>()
        .ok()
        .filter(|_| !size.starts_with('+'))
        .ok_or_else(|| format!("Неверный размер файла {path:?} в git ls-tree"))?;
    Ok(Entry {
        path: path.into(),
        oid: oid.to_ascii_lowercase(),
        size,
        executable,
    })
}

// Each name is scoped to its parent node. Keep the original spelling, including
// the slash on directory names, so only identical directories can be reused.
#[derive(Default)]
struct Paths<'a> {
    names: HashMap<(usize, String), (&'a str, usize)>,
}

impl<'a> Paths<'a> {
    fn insert(&mut self, path: &'a str) -> Result<(), String> {
        if path.is_empty() || path.ends_with('/') {
            return Err(format!("Пустое имя файла в пути {path:?}"));
        }
        let mut parent = 0;
        for segment in path.split_inclusive('/') {
            // Uppercasing alone leaves e.g. ẞ and ß with distinct keys.
            let name = segment.trim_end_matches('/').to_lowercase().to_uppercase();
            if unsafe_name(&name) || (parent == 0 && name == ".CODEWAYMARK") {
                return Err(format!("Недопустимый путь снимка {path:?}"));
            }
            let child = self.names.len() + 1;
            parent = match self.names.entry((parent, name)) {
                Vacant(slot) => {
                    slot.insert((segment, child));
                    child
                }
                Occupied(slot) if segment.ends_with('/') && slot.get().0 == segment => slot.get().1,
                Occupied(_) => return Err(format!("Конфликт путей снимка для {path:?}")),
            };
        }
        Ok(())
    }
}

pub(super) fn unsafe_name(name: &str) -> bool {
    matches!(name, "" | ".GIT" | "GIT~1")
        || name.ends_with([' ', '.'])
        || name.contains(['\\', ':', '*', '?', '"', '<', '>', '|'])
        || name.contains(char::is_control)
        || windows_device(name)
}

fn windows_device(name: &str) -> bool {
    let stem = name
        .split_once('.')
        .map_or(name, |(stem, _)| stem)
        .trim_end_matches(' ');
    if matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$") {
        return true;
    }
    let port = stem
        .strip_prefix("COM")
        .or_else(|| stem.strip_prefix("LPT"));
    matches!(
        port,
        Some("1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³")
    )
}

pub(super) fn check_pointer(path: &str, head: &[u8]) -> Result<(), String> {
    if head.starts_with(b"version https://git-lfs.github.com/spec/")
        || head.starts_with(b"version https://hawser.github.com/spec/")
    {
        return Err(format!(
            "Вместо файла {path:?} получен указатель Git LFS, содержимое не загружено"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const OID: &str = "4d95e489b1a05ea34966087ec073de92556a79f4";

    fn file(path: &str) -> String {
        format!("100644 blob {OID}     892\t{path}\0")
    }

    #[test]
    fn preserves_git_order_modes_sizes_and_unquoted_paths() {
        let listing = file(".gitattributes")
            + &format!("100755 blob {OID}       0\tbin/ тест 1\0")
            + &file("bin/.codewaymark/example");
        let entries = parse(listing.as_bytes()).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(
            entries[0],
            Entry {
                path: ".gitattributes".into(),
                oid: OID.into(),
                size: 892,
                executable: false,
            }
        );
        assert_eq!(entries[1].path, "bin/ тест 1");
        assert!(entries[1].executable);
        assert_eq!(entries[1].size, 0);
        assert_eq!(entries[2].path, "bin/.codewaymark/example");
    }

    #[test]
    fn accepts_sha256_and_large_blobs() {
        let oid = "a".repeat(64);
        let listing = format!("100644 blob {oid} 4294967296\tlarge\0");
        let entries = parse(listing.as_bytes()).unwrap();
        assert_eq!(entries[0].oid, oid);
        assert_eq!(entries[0].size, 4_294_967_296);
    }

    #[test]
    fn refuses_partial_or_corrupt_records_after_a_valid_file() {
        assert!(parse(b"").unwrap().is_empty());
        for bad in [
            format!("100644 blob {OID} 1\tpartial"),
            "\0".into(),
            format!("100644 blob {OID} 1 no-tab\0"),
            format!("100644 blob {OID}\tmissing-size\0"),
            format!("100644 blob {OID} 1 2\textra\0"),
            format!("100644 blob {OID} +1\tsigned\0"),
            format!("100644 blob {OID} 18446744073709551616\toverflow\0"),
            "100644 blob abc 1\tshort\0".into(),
            format!("100644 blob {} 1\tnonhex\0", "z".repeat(40)),
            format!("100644 blob {} 1\tnull\0", "0".repeat(40)),
        ] {
            assert!(parse((file("ok") + &bad).as_bytes()).is_err(), "{bad:?}");
        }
        let mut bytes = file("ok").into_bytes();
        bytes.extend_from_slice(format!("100644 blob {OID} 1\t").as_bytes());
        bytes.extend_from_slice(b"\xff\0");
        assert!(parse(&bytes).unwrap_err().contains("UTF-8"));
    }

    #[test]
    fn explains_unsupported_entries_by_path() {
        for (kind, size, reason) in [
            ("120000 blob", "9", "ссылк"),
            ("160000 commit", "-", "подмодул"),
            ("040000 tree", "-", "040000"),
            ("100644 commit", "1", "commit"),
        ] {
            let listing = format!("{kind} {OID}       {size}\tbad/path\0");
            let error = parse(listing.as_bytes()).unwrap_err();
            assert!(
                error.contains("bad/path") && error.contains(reason),
                "{error}"
            );
        }
    }

    #[test]
    fn refuses_unsafe_or_reserved_names_at_the_boundary() {
        for path in [
            "",
            "/abs",
            "a//b",
            "end/",
            "./file",
            "x/../y",
            "x\\y",
            "C:/file",
            "x:y",
            "a?b",
            "a*b",
            "x\nb",
            "x\tb",
            "dir./x",
            "dir /x",
            ".git",
            "src/.Git/config",
            ".CodeWaymark/db",
            ".codewaymark",
            "git~1/config",
            "AUX",
            "dir/Nul.txt",
            "prn .log",
            "CONIN$",
            "conout$.xyz",
            "dir/LPT9",
            "com¹.ext",
            "LPT²/file",
            "Com3.txt",
        ] {
            assert!(parse(file(path).as_bytes()).is_err(), "{path:?}");
        }
        for path in [
            ".gitignore",
            ".github/actions",
            "com10",
            "console",
            "x/auxiliary.md",
        ] {
            assert_eq!(parse(file(path).as_bytes()).unwrap()[0].path, path);
        }
    }

    #[test]
    fn refuses_duplicate_paths_and_ambiguous_directory_prefixes_in_either_order() {
        for (a, b) in [
            ("a", "a"),
            ("A", "a"),
            ("Дир/Я", "Дир/я"),
            ("src/straße", "src/Straẞe"),
            ("K", "k"),
            ("a", "a/b"),
            ("A", "a/b"),
            ("src/x", "Src/y"),
            ("src/x", "src/X/y"),
        ] {
            for (first, last) in [(a, b), (b, a)] {
                let listing = file(first) + &file("unrelated") + &file(last);
                let error = parse(listing.as_bytes()).unwrap_err();
                assert!(error.contains(last), "{error}");
            }
        }
    }

    #[test]
    fn reports_current_and_legacy_lfs_pointers_only_at_blob_start() {
        for domain in ["git-lfs", "hawser"] {
            let header = format!("version https://{domain}.github.com/spec/v1\noid sha256:");
            let error = check_pointer("img.png", header.as_bytes()).unwrap_err();
            assert!(error.contains("img.png") && error.contains("LFS"));
            assert!(check_pointer("readme", format!("example {header}").as_bytes()).is_ok());
        }
        assert!(check_pointer("empty", b"").is_ok());
        assert!(check_pointer("image", b"\xff\x01").is_ok());
    }
}
