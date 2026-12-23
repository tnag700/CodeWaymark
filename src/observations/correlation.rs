//! Cross-check Redis delivery receipts with OTLP links on the same attempt.
use super::*;

// The existing queue matcher verifies the session, source, broker identifiers,
// acknowledgment and exact call sites. Bind those same stops to explicit OTLP
// events. Version 1 covers one delivery per stream entry in a fresh batch.
const MISSING: &str = "нет события или ссылки OTLP для попытки доставки";
const CONFLICT: &str = "событие OTLP относится к другой попытке или позиции";
const AMBIGUOUS: &str = "неоднозначная связь OTLP для попытки доставки";

type Check<T> = std::result::Result<T, &'static str>;

type Stops<'a> = (&'a Capture, BTreeMap<u32, &'a Value>);

struct Index<'a> {
    stops: BTreeMap<String, Stops<'a>>,
    attempts: BTreeMap<&'a str, usize>,
    spans: &'a BTreeMap<String, Spot>,
}

impl<'a> Index<'a> {
    fn new(spans: &'a BTreeMap<String, Spot>, runs: &'a [Capture]) -> Self {
        let stops = runs
            .iter()
            .map(|run| {
                let events = run
                    .stops
                    .iter()
                    .map(|s| (s.stop.get(), &s.queue_event))
                    .collect();
                (run.scope(), (run, events))
            })
            .collect();
        let mut attempts = BTreeMap::new();
        for attempt in spans.values().filter_map(|s| s.attempt.as_deref()) {
            *attempts.entry(attempt).or_default() += 1;
        }
        Self {
            stops,
            attempts,
            spans,
        }
    }

    fn event(&self, scope: &Value, stop: &Value) -> Check<(&'a Capture, &'a Value)> {
        let n = u32::try_from(stop.as_u64().ok_or(MISSING)?).map_err(|_| MISSING)?;
        self.stops
            .get(scope.as_str().ok_or(MISSING)?)
            .and_then(|(run, stops)| Some((*run, *stops.get(&n)?)))
            .ok_or(MISSING)
    }

    fn span(
        &self,
        event: &Value,
        attempt: &str,
        file: &str,
        line: u32,
    ) -> Check<(&'a str, &'a Spot)> {
        let tag = &event["otlp"];
        let trace = tag["traceId"].as_str().ok_or(MISSING)?;
        let id = tag["spanId"].as_str().ok_or(MISSING)?;
        let k = key(trace, id).ok_or(CONFLICT)?;
        let (id, spot) = self.spans.get_key_value(&k).ok_or(MISSING)?;
        if spot.file != file
            || spot.line != line
            || spot.attempt.as_deref().ok_or(MISSING)? != attempt
            || tag["attemptId"].as_str().ok_or(MISSING)? != attempt
        {
            return Err(CONFLICT);
        }
        Ok((id, spot))
    }

    fn check(&mut self, row: &Row) -> Check<Value> {
        let d = &row.data;
        let (run, send) = self.event(&d["scope"], &d["stop"])?;
        let (_, receive) = self.event(&d["receiver_scope"], &d["receive_stop"])?;
        let to = row.to.as_ref().ok_or(MISSING)?;
        // A whole OTLP tag copied to a different message at the same lines
        // must fail even if that other pair contains a perfectly valid link.
        let batch = run.batch_id.as_deref().ok_or(MISSING)?;
        // Length-prefixed UTF-8 keeps the attempt independent of JSON escaping.
        let mut bytes = Vec::new();
        for field in [
            Some("redis.v1"),
            Some(batch),
            Some(run.build_id.as_str()),
            send["brokerId"].as_str(),
            send["queueId"].as_str(),
            send["groupId"].as_str(),
            send["messageId"].as_str(),
            send["deliveryId"].as_str(),
        ] {
            let value = field.ok_or(MISSING)?.as_bytes();
            bytes.extend_from_slice(
                &u32::try_from(value.len())
                    .map_err(|_| CONFLICT)?
                    .to_be_bytes(),
            );
            bytes.extend_from_slice(value);
        }
        let attempt = digest(&bytes);
        let attempt = &attempt[..32];
        let count = self.attempts.remove(attempt);
        let (from, _) = self.span(send, attempt, &row.file, row.line)?;
        let (dest, spot) = self.span(receive, attempt, &to.file, to.line)?;
        let mut links = spot.refs.iter().filter(|(kind, _)| *kind == "link");
        let sender = links
            .next()
            .and_then(|(_, k)| k.as_deref())
            .ok_or(MISSING)?;
        if sender != from || from == dest {
            return Err(CONFLICT);
        }
        if links.next().is_some() || count != Some(2) {
            return Err(AMBIGUOUS);
        }
        Ok(
            json!({"contract":"redis.v1","from_span":from,"to_span":dest,
                  "attempt":digest(attempt.as_bytes())[..24].to_owned()}),
        )
    }
}

pub(super) fn apply(
    spots: &BTreeMap<String, Spot>,
    runs: &[Capture],
    report: &mut Report,
    incomplete: bool,
) {
    if !incomplete
        && spots.is_empty()
        && !runs
            .iter()
            .flat_map(|r| &r.stops)
            .any(|s| s.queue_event.get("otlp").is_some())
    {
        return;
    }
    let mut index = Index::new(spots, runs);
    for row in report
        .rows
        .iter_mut()
        .filter(|r| r.kind == "observed_queue")
    {
        match index.check(row) {
            Ok(link) => {
                row.data["otlp"] = link;
                row.data["signals"]["otlp"] = json!("linked");
            }
            Err(reason) => {
                report.incomplete = true;
                row.kind = "observation_gap".into();
                row.provenance = "unknown".into();
                row.label = reason.into();
                row.to = None;
                if let Some(fields) = row.data.as_object_mut() {
                    fields.retain(|name, _| {
                        matches!(
                            name.as_str(),
                            "scope"
                                | "stop"
                                | "revision"
                                | "build"
                                | "target"
                                | "project"
                                | "project_sha256"
                        )
                    });
                }
                row.data["signals"] =
                    json!({"otlp":if reason == MISSING { "missing" } else { "conflict" }});
            }
        }
    }
    // Both debugger stops can be absent, leaving no queue row to downgrade.
    // Keep an explicit gap for an unmatched pair without attributing it to a
    // particular DAP session, process or build.
    for spot in spots.values() {
        let Some(attempt) = spot.attempt.as_deref() else {
            continue;
        };
        if index.attempts.remove(attempt).is_some_and(|n| n >= 2) {
            report.incomplete = true;
            report.rows.push(
                Row::new(
                    "observation_gap",
                    &spot.file,
                    spot.line,
                    "для пары OTLP нет соответствующих остановок DAP".into(),
                    "unknown",
                    0,
                )
                .data(json!({"target":"queue","signals":{"otlp":"missing"}})),
            );
        }
    }
    report.incomplete |= incomplete;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn otlp_link_must_identify_the_same_attempt_as_the_dap_receipt() {
        // Independently encoded with Python, including characters escaped by System.Text.Json.
        let attempt = "fb718d2683c8690817289b0faec032c4".to_owned();
        let run = |session: &str, span: &str| {
            serde_json::from_value::<Capture>(json!({
                "revision":"revision", "buildId":"build", "processId":1, "sessionId":session,
                "batchId":"batch",
                "stops":[{"stop":1,"stackFrames":[],"queueEvent":{
                    "brokerId":"broker","queueId":"очередь<&>🚲","groupId":"group",
                    "messageId":"message","deliveryId":"entry","otlp":{
                    "traceId":"a".repeat(32), "spanId":span.repeat(16), "attemptId":attempt
                }}}]
            }))
            .unwrap()
        };
        let runs = [run("sender", "1"), run("recipient", "2")];
        let row = Row::new("observed_queue", "p.cs", 16, "test".into(), "observed", 0)
            .to("p.cs", 21)
            .data(
                json!({"scope":runs[0].scope(),"receiver_scope":runs[1].scope(),
                         "stop":1,"receive_stop":1,"acknowledged":true}),
            );
        let check = |spots: &BTreeMap<String, Spot>, reason: Option<&str>| {
            let mut report = Report::default();
            report.rows.push(row.clone());
            apply(spots, &runs, &mut report, false);
            assert_eq!(report.incomplete, reason.is_some());
            let result = &report.rows[0];
            if let Some(reason) = reason {
                assert_eq!(result.kind, "observation_gap");
                assert_eq!(result.label, reason);
                assert!(result.data.get("acknowledged").is_none());
            } else {
                assert_eq!(result.kind, "observed_queue");
                assert_eq!(result.data["signals"]["otlp"], "linked");
                assert!(!result.data.to_string().contains(&attempt));
            }
        };
        let id = |n: &str| key(&"a".repeat(32), &n.repeat(16)).unwrap();
        let spot = |line, refs| Spot {
            file: "p.cs".into(),
            line,
            attempt: Some(attempt.clone()),
            refs,
            resource: 1,
            interval: None,
        };
        let mut spans = BTreeMap::new();
        check(&spans, Some(MISSING));
        spans.insert(id("1"), spot(16, vec![]));
        spans.insert(id("2"), spot(21, vec![("parent", Some(id("1")))]));
        check(&spans, Some(MISSING));
        spans.insert(id("2"), spot(21, vec![("link", Some(id("1")))]));
        check(&spans, None);
        spans.insert(id("3"), spot(21, vec![]));
        check(&spans, Some(AMBIGUOUS));
        spans.remove(&id("3"));
        spans.get_mut(&id("2")).unwrap().attempt = Some("b".repeat(32));
        check(&spans, Some(CONFLICT));
    }
}
