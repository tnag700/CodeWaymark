//! Pair receipts only within one session or one explicitly selected broker experiment.
use super::*;

#[derive(Clone, Copy)]
struct Event<'a> {
    run: &'a Capture,
    stop: &'a Stop,
}

fn id(value: &Value) -> Option<&str> {
    value.as_str().filter(|s| valid_id(s))
}

fn valid_id(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 256 && !s.chars().any(char::is_control)
}

#[derive(Clone, Copy, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum Broker {
    NatsJetstream,
    RabbitmqQuorum,
}

impl Broker {
    pub(super) fn name(self) -> &'static str {
        match self {
            Self::NatsJetstream => "nats_jetstream",
            Self::RabbitmqQuorum => "rabbitmq_quorum",
        }
    }
}

/// One expected loss of a queue leader in a fixed, trusted cluster experiment.
#[derive(Clone, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct Failover {
    broker: Broker,
    broker_id: String,
    queue_id: String,
    group_id: String,
    previous_leader: String,
    current_leader: String,
}

impl Failover {
    pub(super) fn valid(&self) -> bool {
        self.previous_leader != self.current_leader
            && [
                &self.broker_id,
                &self.queue_id,
                &self.group_id,
                &self.previous_leader,
                &self.current_leader,
            ]
            .iter()
            .all(|s| valid_id(s))
    }

    fn after(&self, event: &Value) -> Option<bool> {
        if event["brokerKind"] != self.broker.name()
            || event["brokerId"] != self.broker_id
            || event["queueId"] != self.queue_id
            || event["groupId"] != self.group_id
        {
            return None;
        }
        let leader = event["leaderId"].as_str()?;
        if leader == self.previous_leader {
            Some(false)
        } else if leader == self.current_leader {
            Some(true)
        } else {
            None
        }
    }

    pub(super) fn ordered(&self, run: &Capture) -> bool {
        let mut changed = false;
        for after in run.stops.iter().filter_map(|s| self.after(&s.queue_event)) {
            if changed && !after {
                return false;
            }
            changed = after;
        }
        true
    }

    fn phase(&self, send: &Value, receive: &Value) -> Option<&'static str> {
        match (self.after(send)?, self.after(receive)?) {
            (false, false) => Some("before"),
            (false, true) => Some("across"),
            (true, true) => Some("after"),
            (true, false) => None,
        }
    }
}

fn opaque(key: Value) -> String {
    digest(key.to_string().as_bytes())[..24].to_owned()
}

// A stream entry number is only meaningful in its own queue. One request
// already pins the experiment, revision, project and build.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Domain<'a> {
    Local(&'a str, &'a str),
    Stream {
        broker: &'a str,
        queue: &'a str,
        group: &'a str,
    },
}

#[derive(Default)]
pub(super) struct Messages<'a> {
    by_message: BTreeMap<(Domain<'a>, &'a str), Vec<Event<'a>>>,
    // A broker entry must not certify two different messages (even if both pairs agree).
    entries: BTreeMap<(Domain<'a>, &'a str), BTreeSet<&'a str>>,
}

impl<'a> Messages<'a> {
    pub(super) fn add(&mut self, run: &'a Capture) {
        let local = run.batch_id.is_none();
        let stops = match run.stops.as_slice() {
            [_, _, last] if local && last.queue_event.is_null() => 2,
            stops => stops.len(),
        };
        for stop in &run.stops[..stops] {
            let event = &stop.queue_event;
            let field = |key: &str| id(&event[key]).unwrap_or("");
            let message = field("messageId");
            let queue = field("queueId");
            let key = if !local {
                let stream = Domain::Stream {
                    broker: field("brokerId"),
                    queue,
                    group: field("groupId"),
                };
                if let Some(entry) = id(&event["deliveryId"]) {
                    self.entries
                        .entry((stream, entry))
                        .or_default()
                        .insert(message);
                }
                (stream, message)
            } else if stops == 2 {
                // Legacy single-pair captures give one diagnostic even for conflicting IDs.
                (Domain::Local(&run.session_id, ""), "")
            } else {
                (Domain::Local(&run.session_id, queue), message)
            };
            self.by_message
                .entry(key)
                .or_default()
                .push(Event { run, stop });
        }
    }

    pub(super) fn finish(self, context: &Evidence<'_>, report: &mut Report) {
        let mut sites = BTreeMap::new();
        for events in self.by_message.values() {
            let (send, receive) = match events.as_slice() {
                [a, b]
                    if a.stop.queue_event["kind"] == "send"
                        && b.stop.queue_event["kind"] == "receive" =>
                {
                    (*a, *b)
                }
                [b, a]
                    if a.stop.queue_event["kind"] == "send"
                        && b.stop.queue_event["kind"] == "receive" =>
                {
                    (*a, *b)
                }
                _ => {
                    let event = events[0];
                    context.record(
                        report,
                        event.run,
                        Some(event.stop.stop),
                        Err("нет единственной пары отправки и получения"),
                    );
                    continue;
                }
            };
            let hit = self.confirm(context, send, receive, &mut sites);
            context.record(report, send.run, Some(send.stop.stop), hit);
        }
    }

    fn confirm(
        &self,
        context: &Evidence<'_>,
        send: Event<'a>,
        receive: Event<'a>,
        sites: &mut Sites<'a>,
    ) -> std::result::Result<Row, &'static str> {
        let (key, consumer) = self
            .identity(send, receive)
            .ok_or("не совпадают идентификаторы сообщения или нет подтверждения получения")?;
        let a = send.run.breakpoint(send.stop)?;
        let b = receive.run.breakpoint(receive.stop)?;
        let project = send.run.project.as_deref().ok_or("не указан проект")?;
        let pair = (position(a)?, position(b)?);
        let mut row = sites
            .entry(pair)
            .or_insert_with(|| {
                workspace::delivery(context.root, context.clean, context.rows, project, [a, b])
            })
            .clone()
            .ok_or("нет однозначной связи очереди в этом сценарии и исходниках")?;
        row.data["correlation"] = json!(key);
        row.data["receive_stop"] = json!(receive.stop.stop);
        let sent = &send.stop.queue_event;
        let received = &receive.stop.queue_event;
        if let Some(change) = &context.request.failover {
            let phase = change
                .phase(sent, received)
                .ok_or("брокер или лидер не соответствует опыту смены лидера")?;
            row.data["broker"] = json!(change.broker);
            row.data["failover"] = json!(phase);
        } else if [sent, received]
            .iter()
            .any(|e| e.get("leaderId").is_some() || e.get("brokerKind").is_some())
        {
            return Err("не указаны условия проверки смены лидера");
        }
        if let Some(consumer) = consumer {
            row.data["receiver_scope"] = json!(receive.run.scope());
            row.data["consumer"] = json!(consumer);
            row.data["acknowledged"] = json!(true);
        }
        Ok(row)
    }

    fn identity(&self, send: Event<'a>, receive: Event<'a>) -> Option<(String, Option<String>)> {
        let a = &send.stop.queue_event;
        let b = &receive.stop.queue_event;
        if !send.run.same_source(a) || !receive.run.same_source(b) {
            return None;
        }
        let common = |name: &str| id(&a[name]).filter(|_| a[name] == b[name]);
        let queue = common("queueId")?;
        let message = common("messageId")?;
        let Some(batch) = &send.run.batch_id else {
            if send.stop.stop >= receive.stop.stop
                || [
                    "brokerId",
                    "groupId",
                    "deliveryId",
                    "acknowledged",
                    "consumerId",
                ]
                .iter()
                .any(|k| a.get(*k).is_some() || b.get(*k).is_some())
            {
                return None;
            }
            return Some((opaque(json!([send.run.scope(), queue, message])), None));
        };
        let broker = common("brokerId")?;
        let group = common("groupId")?;
        let entry = common("deliveryId")?;
        let domain = Domain::Stream {
            broker,
            queue,
            group,
        };
        if send.run.session_id == receive.run.session_id
            || b["acknowledged"] != true
            || self.entries.get(&(domain, entry))?.len() != 1
        {
            return None;
        }
        let consumer = id(&b["consumerId"])?;
        let stream = json!([batch, broker, queue, group]);
        Some((
            opaque(json!([stream, message, entry])),
            Some(opaque(json!([stream, consumer]))),
        ))
    }
}

// Cache only the static association for identical source bytes and coordinates.
// The breakpoint and receipt checks above still run for every message.
type Position<'a> = (&'a str, u64, &'a str);
type Sites<'a> = BTreeMap<(Position<'a>, Position<'a>), Option<Row>>;

fn position(frame: &Value) -> std::result::Result<Position<'_>, &'static str> {
    let src = &frame["source"];
    match (
        src["path"].as_str(),
        frame["line"].as_u64(),
        src["sha256"].as_str(),
    ) {
        (Some(file), Some(line), Some(hash)) => Ok((file, line, hash)),
        _ => Err("нет координат или хеша исходника"),
    }
}
