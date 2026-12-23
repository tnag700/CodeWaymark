//! A single Python run must demonstrate all five stages of a broker partition.
use super::*;

const NODES: [u8; 3] = [1, 2, 3];
const PHASES: [&str; 5] = [
    "baseline",
    "partition",
    "no_quorum",
    "recovered",
    "rejoined",
];

// Public evidence only. Derive line and stop from the verified breakpoint,
// never from exporter-provided fields inside recoveryEvent.
#[derive(Deserialize, Serialize)]
struct Stage<'a> {
    phase: &'a str,
    #[serde(skip_deserializing)]
    line: u32,
    #[serde(skip_deserializing)]
    stop: u32,
    connected: Vec<u8>,
    paused: Vec<u8>,
    leader: Option<u8>,
    node: u8,
    generation: u64,
    failures: u64,
    outcome: &'a str,
    #[serde(rename(deserialize = "lateProbe"))]
    late_probe: bool,
}

impl<'a> Stage<'a> {
    fn from_event(event: &'a Value, phase: &str, messages: &mut BTreeSet<&'a str>) -> Option<Self> {
        let stage = Self::deserialize(event).ok()?;
        // Explicit null distinguishes a missing leader or receipt from a missing field.
        event.get("leader")?;
        let message = event["messageId"].as_str()?;
        (stage.phase == phase
            && stage.connected.contains(&stage.node)
            && !message.trim().is_empty()
            && messages.insert(message)
            && stage.receipt(message, event.get("receivedId")?))
        .then_some(stage)
    }

    fn receipt(&self, message: &str, received: &Value) -> bool {
        if self.phase == "no_quorum" {
            return self.leader.is_none()
                && matches!(self.outcome, "timeout" | "unavailable")
                && received.is_null();
        }
        self.paused.is_empty()
            && self
                .leader
                .is_some_and(|leader| self.connected.contains(&leader))
            && self.outcome == "ack"
            && received == message
    }

    fn follows(&self, previous: &Self) -> bool {
        self.line > previous.line
            && self.failures >= previous.failures
            && self.generation >= previous.generation
            && (self.node == previous.node || self.generation > previous.generation)
            && (!previous.late_probe || self.late_probe)
    }

    fn initial(&self) -> bool {
        self.connected == NODES
            && self.leader == Some(self.node)
            && self.generation == 1
            && self.failures == 0
    }

    fn reconnected(&self, first: &Self) -> bool {
        let majority = NODES.iter().filter(|&&n| n != first.node);
        self.connected.iter().eq(majority) && self.generation >= 2 && self.failures >= 1
    }

    fn isolated(&self, split: &Self) -> bool {
        let others = split.connected.iter().filter(|&&n| n != split.node);
        self.connected == split.connected
            && self.node == split.node
            && self.paused.iter().eq(others)
            && !self.late_probe
    }
}

fn topology(stages: &[Stage<'_>]) -> bool {
    let [first, split, minority, recovered, joined] = stages else {
        return false;
    };
    first.initial()
        && split.reconnected(first)
        && minority.isolated(split)
        && recovered.connected == split.connected
        && joined.connected == NODES
        && stages.windows(2).all(|pair| pair[1].follows(&pair[0]))
}

// Restrict evidence to standalone calls directly in the indexed entry function.
// The same indentation in another function or in a string is insufficient.
fn call_sites(entry: &Row, text: &str) -> Option<BTreeSet<u32>> {
    let tree = crate::syntax::tree("python", text)?;
    let root = tree.root_node();
    if root.has_error() {
        return None;
    }
    let mut cursor = root.walk();
    let mut functions = root.named_children(&mut cursor).filter(|n| {
        n.kind() == "function_definition"
            && n.child_by_field_name("name")
                .is_some_and(|name| text[name.byte_range()] == entry.label)
    });
    let function = functions.next()?;
    if functions.next().is_some() || function.start_position().row + 1 != entry.line as usize {
        return None;
    }
    let body = function.child_by_field_name("body")?;
    let sites = body
        .named_children(&mut body.walk())
        .filter(|stmt| {
            let line = stmt.start_position().row;
            stmt.kind() == "expression_statement"
                && stmt
                    .named_child(0)
                    .is_some_and(|expr| expr.kind() == "call")
                && stmt.end_position().row == line
                && stmt
                    .prev_named_sibling()
                    .is_none_or(|prev| prev.end_position().row < line)
                && stmt
                    .next_named_sibling()
                    .is_none_or(|next| next.start_position().row > line || next.kind() == "comment")
        })
        .map(|stmt| stmt.start_position().row as u32 + 1)
        .collect();
    Some(sites)
}

pub(super) fn checkpoint_lines(
    runs: &[Capture],
    evidence: &Evidence<'_>,
) -> std::result::Result<Vec<u32>, &'static str> {
    let entry = &evidence.rows[0];
    if entry.kind != "entry" || !entry.file.ends_with(".py") {
        return Err("нужна функция входа Python");
    }
    let source = read_source(evidence.root, &entry.file, evidence.clean)
        .ok_or("недоступен исходник опыта")?;
    let sha = digest(source.as_bytes());
    let sites = call_sites(entry, &source).ok_or("не удалось подтвердить функцию входа Python")?;
    let mut lines = Vec::new();
    for (run, stop) in runs
        .iter()
        .flat_map(|run| run.stops.iter().map(move |stop| (run, stop)))
    {
        let frame = run.breakpoint(stop)?;
        let line = stop.requested_line.ok_or("нет строки точки")?.get();
        let file = frame["source"]["path"]
            .as_str()
            .and_then(|path| project_file(evidence.root, path));
        if file.as_deref() != Some(&entry.file)
            || frame["source"]["sha256"] != sha
            || !sites.contains(&line)
        {
            return Err("точка не соответствует вызову в функции входа");
        }
        lines.push(line);
    }
    Ok(lines)
}

pub(super) fn confirm(
    run: &Capture,
    evidence: &Evidence<'_>,
) -> std::result::Result<Row, &'static str> {
    let entry = &evidence.rows[0];
    let broker = evidence.request.broker.ok_or("не указан брокер")?;
    if run.stops.len() != PHASES.len() || !run.waits.is_empty() {
        return Err("нужны пять остановок одного опыта");
    }
    let lines = checkpoint_lines(std::slice::from_ref(run), evidence)?;
    let mut messages = BTreeSet::new();
    let mut stages = Vec::with_capacity(PHASES.len());
    for ((stop, phase), line) in run.stops.iter().zip(PHASES).zip(lines) {
        let event = &stop.metadata["recoveryEvent"];
        if stop.stop.get() as usize != stages.len() + 1
            || !stop.queue_event.is_null()
            || !run.same_source(event)
            || event["brokerKind"] != broker.name()
            || event["running"] != json!(NODES)
        {
            return Err("событие не соответствует остановке или составу кластера");
        }
        let mut stage = Stage::from_event(event, phase, &mut messages)
            .ok_or("событие или квитанция не соответствует этапу опыта")?;
        stage.line = line;
        stage.stop = stop.stop.get();
        stages.push(stage);
    }
    if !topology(&stages) {
        return Err("нарушена последовательность разделения и восстановления");
    }
    Ok(Row::new(
        "observed_recovery",
        &entry.file,
        entry.line,
        "Восстановление соединения с брокером".into(),
        "observed",
        0,
    )
    .data(json!({"stages":stages})))
}
