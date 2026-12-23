//! A narrow workspace contract for SDK projects with local sources.
use super::*;

pub(super) fn manifest(
    root: &Path,
    clean: &Option<Paths>,
    project: &str,
    entry: &str,
) -> Option<String> {
    if project_file(root, project)? != project || !owns(root, project, entry) {
        return None;
    }
    Some(digest(read_source(root, project, clean)?.as_bytes()))
}

// No MSBuild evaluation. A second manifest or a nearer nested project makes
// the source ineligible. Require the exact relative spelling even on Windows.
pub(super) fn owns(root: &Path, project: &str, file: &str) -> bool {
    fn owner(root: &Path, file: &str) -> Option<PathBuf> {
        for dir in Path::new(file).parent()?.ancestors() {
            let mut found = None;
            for entry in fs::read_dir(root.join(dir)).ok()? {
                let path = dir.join(entry.ok()?.file_name());
                if path
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("csproj"))
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some(path);
                }
            }
            if found.is_some() {
                return found;
            }
        }
        None
    }
    file.ends_with(".cs")
        && project_file(root, file).as_deref() == Some(file)
        && owner(root, file).as_deref() == Some(Path::new(project))
}

// Line-only breakpoints cannot disambiguate several operations on one line.
// Restrict this proof to a direct send of a local and a direct receive.
fn direct(line: &str, field: &str, send: bool) -> bool {
    if send {
        return line
            .strip_prefix(&format!("{field}.Enqueue("))
            .and_then(|arg| arg.strip_suffix(");"))
            .is_some_and(|arg| identifier(arg.trim()));
    }
    let Some((lhs, rhs)) = line.split_once('=') else {
        return false;
    };
    let mut names = lhs.split_whitespace();
    names.next().is_some_and(identifier)
        && names.next().is_none_or(identifier)
        && names.next().is_none()
        && rhs.trim() == format!("{field}.Dequeue();")
}

pub(super) fn delivery(
    root: &Path,
    clean: &Option<Paths>,
    rows: &[Row],
    project: &str,
    [send, receive]: [&Value; 2],
) -> Option<Row> {
    let at = |frame: &Value, file: &str, line: u32| {
        frame["source"]["path"] == file && frame["line"] == line
    };
    let mut edges = rows.iter().filter(|r| {
        r.kind == "queue"
            && r.data["terminal"] != true
            && at(send, &r.file, r.line)
            && r.to
                .as_ref()
                .is_some_and(|to| at(receive, &to.file, to.line))
    });
    let edge = edges.next()?;
    let to = edge.to.as_ref()?;
    let channel = edge.data["channel"].as_str()?;
    let field = channel.rsplit('.').next()?;
    let declaration = edge.data["channel_file"].as_str()?;
    if edges.next().is_some() || (declaration != edge.file && declaration != to.file) {
        return None;
    }
    for (frame, file, line, sending) in [
        (send, &edge.file, edge.line, true),
        (receive, &to.file, to.line, false),
    ] {
        if !owns(root, project, file) {
            return None;
        }
        let text = read_source(root, file, clean)?;
        let statement = text.lines().nth(line.checked_sub(1)? as usize)?.trim();
        if digest(text.as_bytes()) != frame["source"]["sha256"].as_str()?
            || !direct(statement, field, sending)
        {
            return None;
        }
    }
    Some(
        Row::new(
            "observed_queue",
            &edge.file,
            edge.line,
            edge.label.clone(),
            "observed",
            edge.depth,
        )
        .to(&to.file, to.line)
        .data(
            json!({"from":edge.data["from"],"to":edge.data["to"],"channel":channel,
            "channel_file":declaration,
            "sha256":send["source"]["sha256"],"receiver_sha256":receive["source"]["sha256"]}),
        ),
    )
}
