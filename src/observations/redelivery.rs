//! One committed effect across two processes after the original leader was lost.
use super::*;

// Keep private receipt and boot identities out of the serializable summary.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Event<'a> {
    phase: &'a str,
    #[serde(borrow)]
    boots: [Option<&'a str>; 3],
    leader: u8,
    message_id: &'a str,
    record_id: &'a str,
    redelivered: bool,
    applied: bool,
    effects: u64,
    acknowledged: bool,
    terminated_before_ack: bool,
}

impl<'a> Event<'a> {
    fn read(run: &Capture, stop: &'a Stop, broker: queue::Broker) -> Option<Self> {
        let raw = &stop.metadata["redeliveryEvent"];
        let event = Self::deserialize(raw).ok()?;
        (stop.queue_event.is_null()
            && stop.metadata.get("recoveryEvent").is_none()
            && run.same_source(raw)
            && raw["brokerKind"] == broker.name()
            && raw["node"] == event.leader
            && (1..=3).contains(&event.leader)
            && event.effects == 1)
            .then_some(event)
    }

    fn committed(&self) -> bool {
        let [Some(a), Some(b), Some(c)] = self.boots else {
            return false;
        };
        self.phase == "committed"
            && self.applied
            && !self.redelivered
            && !self.acknowledged
            && self.terminated_before_ack
            && [a, b, c, self.message_id, self.record_id]
                .iter()
                .all(|id| !id.trim().is_empty())
            && a != b
            && b != c
            && c != a
    }

    fn retry_of(&self, first: &Self) -> bool {
        let mut survivors = first.boots;
        survivors[usize::from(first.leader - 1)] = None;
        self.boots == survivors
            && self.leader != first.leader
            && self.message_id == first.message_id
            && self.record_id == first.record_id
            && self.redelivered
            && !self.applied
            && !self.terminated_before_ack
    }

    fn stage(&self, stop: &Stop, line: u32) -> Value {
        let live: Vec<_> = self
            .boots
            .iter()
            .enumerate()
            .filter_map(|(i, boot)| boot.map(|_| i + 1))
            .collect();
        json!({"phase":self.phase,"stop":stop.stop,"line":line,"live":live,
            "leader":self.leader,"redelivered":self.redelivered,"applied":self.applied,
            "effects":self.effects,"acknowledged":self.acknowledged})
    }
}

pub(super) fn confirm(
    runs: &[Capture],
    evidence: &Evidence<'_>,
) -> std::result::Result<Row, &'static str> {
    let [first, retry] = runs else {
        return Err("нужны два запуска для проверки повтора");
    };
    for run in runs {
        run.check_run(evidence.request, None)?;
    }
    if first.session_id == retry.session_id
        || first.process_id == retry.process_id
        || !first.waits.is_empty()
        || !retry.waits.is_empty()
    {
        return Err("нужны разные процессы и сеансы без событий ожидания");
    }
    let ([commit], [duplicate, ack]) = (first.stops.as_slice(), retry.stops.as_slice()) else {
        return Err("нужна одна остановка до сбоя и две после");
    };
    let lines = recovery::checkpoint_lines(runs, evidence)?;
    let [before, again, after] = lines.as_slice() else {
        return Err("нужны три точки проверки");
    };
    if [commit.stop.get(), duplicate.stop.get(), ack.stop.get()] != [1, 1, 2]
        || before != again
        || after <= again
    {
        return Err("не совпадают точки до подтверждения или нарушен порядок");
    }
    let broker = evidence.request.broker.ok_or("не указан брокер")?;
    let original = Event::read(first, commit, broker).ok_or("не подтверждена первая доставка")?;
    let repeat = Event::read(retry, duplicate, broker).ok_or("не подтверждён повтор")?;
    let receipt = Event::read(retry, ack, broker).ok_or("нет квитанции подтверждения")?;
    if !original.committed()
        || !repeat.retry_of(&original)
        || repeat.phase != "duplicate"
        || repeat.acknowledged
        || !receipt.retry_of(&original)
        || receipt.phase != "acknowledged"
        || !receipt.acknowledged
        || repeat.leader != receipt.leader
    {
        return Err("расходятся данные об отказе лидера, повторе или результате транзакции");
    }
    let entry = &evidence.rows[0];
    let stages = [
        original.stage(commit, *before),
        repeat.stage(duplicate, *again),
        receipt.stage(ack, *after),
    ];
    Ok(Row::new(
        "observed_redelivery",
        &entry.file,
        entry.line,
        "Повторная доставка после отказа виртуального хоста".into(),
        "observed",
        0,
    )
    .data(json!({"retry_scope":retry.scope(),"stages":stages})))
}
