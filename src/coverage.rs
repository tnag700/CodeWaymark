//! Evidence for one map step. Only same-kind edges between named participants
//! count as matched. A call cannot establish an externally visible side effect.
use super::*;

impl Check {
    pub(super) fn coverage_2_3(&self) -> &'static str {
        match self.evidence {
            "implementation_call" | "result_branches" => "partial",
            _ => self.coverage_2_4(),
        }
    }

    pub(super) fn coverage_2_4(&self) -> &'static str {
        match self.evidence {
            "event_binding" | "registered_call" | "endpoint_call" | "parameter_write"
            | "handler_call" => "partial",
            _ => self.coverage_2_5(),
        }
    }

    pub(super) fn coverage_2_5(&self) -> &'static str {
        match self.evidence {
            "external_call" | "unverified_target" | "modeled_write" => "matched",
            "file_replace" => "partial",
            _ => self.coverage(),
        }
    }

    pub(super) fn coverage(&self) -> &'static str {
        match self.status {
            "matched" => "matched",
            "shifted" => "shifted",
            "review" if self.evidence == "none" => "none",
            "review" => "partial",
            _ => "unverified",
        }
    }
}

fn in_file(file: &str, role: &str) -> bool {
    role == file || Path::new(file).file_name().and_then(|f| f.to_str()) == Some(role)
}

fn roles(participant: &str) -> impl Iterator<Item = &str> {
    participant
        .split('·')
        .flat_map(|group| group.split(" / "))
        .map(str::trim)
        .filter(|role| !role.is_empty())
}

pub(super) fn file_stem_in(participant: &str, file: &str) -> bool {
    let stem = Path::new(file).file_stem().and_then(|s| s.to_str());
    roles(participant).any(|role| Some(role) == stem)
}

pub(super) fn same_scope(scope: &str, name: &str) -> bool {
    scope == name || scope.rsplit('.').next() == Some(name)
}

pub(super) fn qualified(actual: &str, name: &str) -> bool {
    let symbol = actual.replace("::", ".");
    let name = name.replace("::", ".");
    symbol == name
        || symbol.rsplit_once('.').is_some_and(|(scope, method)| {
            method == name
                || name
                    .rsplit_once('.')
                    .is_some_and(|(owner, op)| method == op && same_scope(scope, owner))
        })
}

// Accept either the declaring type or its full scope, never an arbitrary
// suffix. Local functions in a generated entry point retain its owning type.
pub(super) fn role(participant: &str, file: &str, method: &str) -> bool {
    let symbol = method
        .split('@')
        .next()
        .unwrap_or_default()
        .replace("::", ".");
    let scope = symbol
        .rsplit_once('.')
        .map(|(owner, _)| owner.strip_suffix(".<Main>$").unwrap_or(owner));
    roles(participant).any(|name| {
        in_file(file, name)
            || scope.is_some_and(|owner| same_scope(owner, &name.replace("::", ".")))
    })
}

impl Event {
    pub(super) fn resolved(&self) -> bool {
        self.destination
            .as_ref()
            .is_some_and(|(file, line)| !file.is_empty() && *line > 0)
    }

    pub(super) fn site_matches(&self, name: &str) -> bool {
        self.site.as_deref().is_some_and(|site| {
            site == name || self.resolved() && name.contains('.') && qualified(site, name)
        })
    }

    pub(super) fn named_in(&self, stages: &[&str]) -> bool {
        if self.kind == "instantiates" {
            return false;
        }
        stages
            .iter()
            .filter(|s| self.accepts_types(s))
            .filter(|s| !s.ends_with(')') || matches!(self.kind.as_str(), "call" | "event"))
            .filter_map(|s| chain::operation(s))
            .any(|op| self.site_matches(op) || qualified(&self.name, op))
    }
}

impl Step {
    pub(super) fn assessment(&self) -> Value {
        let gap = match self.check.evidence {
            "event_binding" => "subscription_lifetime_and_delivery",
            "registered_call" => "runtime_selection",
            "endpoint_call" => "payload_and_delivery",
            "parameter_write" => "guards_and_persistence",
            "handler_call" => "exception_and_branch_selection",
            "event_route" => "subscription_lifetime_and_delivery",
            "http_link" | "http_route" => "payload_and_delivery",
            "tool_handler" => "runtime_selection",
            "implementation_call" => "guards_and_dispatch",
            "write_effect" | "write_route" | "file_replace" => "guards_and_persistence",
            "result_branches" => "selected_branch_and_return_type",
            "result_alternatives" => "unverified_exits_or_binding",
            "effect_call" => "effect_unverified",
            "external_call" => "external_body_unavailable",
            "modeled_write" => "effect_unverified",
            "unverified_target" => "declaration_unverified",
            _ if self.coverage != "matched" => "transition_unverified",
            _ => "contract_requirements_unlabelled",
        };
        let operations = match self.operations.as_ref().and_then(Value::as_array) {
            Some(items) if items.iter().any(|op| op["status"] == "ambiguous") => "ambiguous",
            Some(items) if items.iter().any(|op| op["status"] != "found") => "missing",
            Some(items) if !items.is_empty() => "all_extracted_found",
            _ => "unknown",
        };
        let mut assessment = json!({"coverage_2_3":self.check.coverage_2_3(),"coverage_2_4":self.check.coverage_2_4(),"contract":"open","gap":gap,"operations":operations});
        assessment["coverage_2_5"] = json!(self.check.coverage_2_5());
        if let Some(target) = self.tracking.target {
            assessment["target"] = json!(target);
        }
        if let Some(arguments) = self.tracking.arguments {
            assessment["arguments"] = json!(arguments);
        }
        if !self.tracking.linked_pairs.is_empty() {
            assessment["linked_pairs"] = json!(self.tracking.linked_pairs);
        }
        if matches!(self.coverage, "partial" | "none") {
            assessment["blocker"] = json!(match (self.edge.kind.as_str(), self.check.evidence) {
                (_, "http_link" | "http_route") => "route_target_unverified",
                (_, "tool_handler") => "registration_target_unverified",
                ("error", _) => "exception_path_missing",
                ("event", _) => "publication_or_handler_unverified",
                ("write", _) => "write_path_unverified",
                ("return", _) => "return_recipient_unverified",
                (_, "declaration_detail") => "caller_unverified",
                (_, "target") => "origin_unverified",
                (_, "instantiation") => "constructor_only",
                _ if operations == "ambiguous" => "ambiguous_operation",
                _ if self.coverage == "none" => "no_local_witness",
                _ => "participant_binding_unverified",
            });
        }
        if matches!(self.check.evidence, "event_route" | "event_binding")
            && let Some(context) = &self.tracking.event_context
        {
            assessment["event"] = context.clone();
        }
        assessment
    }

    pub(super) fn normalized_contract(&self) -> String {
        self.edge
            .contract
            .replace("->", "→")
            .replace("::", ".")
            .replace("?.", ".")
    }

    // The analyzer reports three facts for collection mutations. A field
    // access alone cannot distinguish inspection from a mutation.
    pub(super) fn collection_write(&self, evidence: &Evidence, stages: &[&str]) -> Option<Check> {
        if self.edge.kind != "write" {
            return None;
        }
        let mut writes = evidence.events.iter().filter(|e| {
            e.kind == "write"
                && (self.first..=self.last).contains(&e.line)
                && self.owns(e)
                && e.owner_line.is_some()
                && stages
                    .iter()
                    .filter(|s| e.accepts_types(s))
                    .filter_map(|s| chain::operation(s))
                    .any(|op| op == e.name)
        });
        let write = writes.next()?;
        if writes.next().is_some() {
            return None;
        }
        let (receiver, operation) = write.name.rsplit_once('.')?;
        let (_, field) = receiver.rsplit_once('.')?;
        let same = || {
            evidence.events.iter().filter(|e| {
                e.line == write.line && e.owner == write.owner && e.owner_line == write.owner_line
            })
        };
        let mut reads =
            same().filter(|e| e.kind == "read" && e.name.rsplit('.').next() == Some(field));
        let read = reads.next()?;
        let mut calls =
            same().filter(|e| e.kind == "call" && e.name.rsplit('.').next() == Some(operation));
        let call = calls.next()?;
        if reads.next().is_some()
            || !read.resolved()
            || !self.targets(read)
            || calls.next().is_some()
            || call.site.as_deref() != Some(&write.name)
        {
            return None;
        }
        let mut result = self.observation(write, "review", "modeled_write");
        result.proof = Some(format!("{} · {}", result.proof?, read.name));
        result.transfers = call.transfers.clone();
        Some(result)
    }

    pub(super) fn received_result(&self, e: &Event) -> bool {
        e.kind == "call"
            && e.received
            && e.resolved()
            && self.site_in(&self.target, e)
            && self.destination_in(&self.origin, e)
    }

    pub(super) fn result_site(&self, evidence: &Evidence, stages: &[&str]) -> Option<Check> {
        if self.edge.kind != "return" || crate::flows::is_test(&self.file) {
            return None;
        }
        let mut results = evidence.events.iter().filter(|e| {
            self.received_result(e)
                && (self.first..=self.last).contains(&e.line)
                && e.named_in(stages)
        });
        let event = results.next()?;
        let mut check = self.observation(event, "review", "result_site");
        let mut seen = BTreeSet::from([&event.name]);
        for next in results {
            if event.owner_line.is_none()
                || next.owner != event.owner
                || next.owner_line != event.owner_line
                || !seen.insert(&next.name)
            {
                return None;
            }
            check
                .transfers
                .push_str(&json!([next.name, next.line, next.transfers]).to_string());
        }
        Some(check)
    }

    // Enumerated members can occur on different branches. Require a common
    // type and method but make no claim about order or delivery.
    pub(super) fn member_group(&self, evidence: &Evidence, stages: &[&str]) -> Option<Check> {
        let mut group = Vec::new();
        for stage in stages {
            let mut candidates = evidence.events.iter().filter(|e| {
                matches!(e.kind.as_str(), "event" | "read")
                    && e.resolved()
                    && (self.first..=self.last).contains(&e.line)
                    && e.owner_line.is_some()
                    && (self.owns(e) || self.site_in(&self.target, e))
                    && e.named_in(&[stage])
            });
            if let Some(e) = candidates.next()
                && candidates.next().is_none()
            {
                group.push(e);
            }
        }
        let (&first, rest) = group.split_first()?;
        let class = first.name.rsplit_once('.')?.0;
        if rest.is_empty()
            || !(self.targets(first) || stages.contains(&first.name.as_str()))
            || rest.iter().any(|e| {
                e.kind != first.kind
                    || e.name == first.name
                    || e.owner != first.owner
                    || e.owner_line != first.owner_line
                    || e.name.rsplit_once('.').map(|s| s.0) != Some(class)
            })
        {
            return None;
        }
        let mut result = self.observation(
            first,
            "review",
            if first.kind == "event" {
                "event_detail"
            } else {
                "member_detail"
            },
        );
        result.proof = Some(format!(
            "{} · {}",
            result.proof?,
            rest.iter()
                .map(|e| e.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        ));
        result.transfers =
            json!(group.iter().map(|e| &e.transfers).collect::<Vec<_>>()).to_string();
        Some(result)
    }

    pub(super) fn owns_site(&self, event: &Event) -> bool {
        self.site_in(&self.origin, event)
    }

    fn site_in(&self, participant: &str, event: &Event) -> bool {
        self.owner_in(participant, event.owner.as_deref())
    }

    pub(super) fn owner_in(&self, participant: &str, owner: Option<&str>) -> bool {
        role(participant, &self.file, owner.unwrap_or_default())
            || owner == Some("<module>") && file_stem_in(participant, &self.file)
    }

    pub(super) fn targets(&self, event: &Event) -> bool {
        self.destination_in(&self.target, event)
    }

    pub(super) fn destination_in(&self, participant: &str, event: &Event) -> bool {
        let file = event
            .destination
            .as_ref()
            .filter(|(_, line)| *line > 0)
            .map_or("", |(file, _)| file.as_str());
        role(participant, file, &event.name)
    }

    // One resolved operation can anchor a business step whose final
    // recipient differs from the direct callee. Do not select among overloads.
    pub(super) fn local_call(&self, evidence: &Evidence, stages: &[&str]) -> Option<Check> {
        let mut found = evidence.events.iter().filter(|e| {
            e.kind == "call"
                && e.resolved()
                && e.owner_line.is_some()
                && (self.first..=self.last).contains(&e.line)
                && self.owns(e)
                && stages.iter().any(|s| {
                    if s.ends_with(')') {
                        e.named_in(&[s])
                    } else {
                        s.contains('.') && e.site.as_deref() == Some(*s)
                    }
                })
        });
        let event = found.next()?;
        found
            .next()
            .is_none()
            .then(|| self.observation(event, "review", "operation_detail"))
    }

    // The target may be called by an intermediary outside the named origin.
    // The call alone says nothing about delivery or persistence.
    pub(super) fn target_operation(&self, evidence: &Evidence, stages: &[&str]) -> Option<Check> {
        if !matches!(self.edge.kind.as_str(), "event" | "write")
            || crate::flows::is_test(&self.file)
        {
            return None;
        }
        let mut calls = evidence.events.iter().filter(|e| {
            e.kind == "call"
                && (self.first..=self.last).contains(&e.line)
                && self.targets(e)
                && stages
                    .iter()
                    .take(12)
                    .any(|s| s.ends_with(')') && e.named_in(&[s]))
        });
        let call = calls.next()?;
        (calls.next().is_none()
            && call.resolved()
            && call.owner.is_some()
            && call.owner_line.is_some())
        .then(|| self.observation(call, "review", "target_operation"))
    }

    // A mapped step may describe the recipient's implementation or module
    // initialization. This witness cannot establish a caller or an order.
    pub(super) fn participant_call(&self, e: &Event) -> bool {
        if !matches!(e.kind.as_str(), "call" | "instantiates")
            || !e.resolved()
            || crate::flows::is_test(&self.file)
        {
            return false;
        }
        let participants = [&self.origin, &self.target];
        if e.owner_line.is_none() && e.owner.as_deref() != Some("<module>") {
            // A callback without an indexed scope can at most witness a
            // file-local operation in an explicitly named file.
            return e
                .destination
                .as_ref()
                .is_some_and(|(file, _)| file == &self.file)
                && participants
                    .iter()
                    .any(|p| roles(p).any(|r| in_file(&self.file, r)));
        }
        participants
            .iter()
            .any(|p| self.site_in(p, e) || file_stem_in(p, &self.file))
    }

    pub(super) fn local_member(&self, e: &Event) -> bool {
        e.kind == "read"
            && e.resolved()
            && e.owner_line.is_some()
            && !crate::flows::is_test(&self.file)
            && (self.owns_site(e) || self.site_in(&self.target, e))
    }

    // A qualified member used in a view is evidence of a read, not of delivery.
    pub(super) fn member_site(&self, evidence: &Evidence, stages: &[&str]) -> Option<Check> {
        if self.edge.kind != "event" {
            return None;
        }
        let mut reads = evidence.events.iter().filter(|e| {
            (self.first..=self.last).contains(&e.line)
                && self.local_member(e)
                && e.name.contains('.')
                && stages.contains(&e.name.as_str())
        });
        let event = reads.next()?;
        reads
            .next()
            .is_none()
            .then(|| self.observation(event, "review", "member_site"))
    }

    pub(super) fn tool_name(&self) -> Option<&str> {
        if self.edge.kind != "call" {
            return None;
        }
        let name = self.edge.contract.split_once('(')?.0.trim();
        // A call explicitly qualified by the recipient is already scoped.
        if name
            .rsplit_once('.')
            .is_some_and(|(owner, _)| owner == self.target)
        {
            return None;
        }
        let contract = self.edge.contract.replace("->", "→");
        let first = *chain::stages(&contract, true)?.first()?;
        (first.ends_with(')')
            && chain::operation(first) == Some(name)
            && !name.is_empty()
            && name
                .chars()
                .all(|c| c.is_alphanumeric() || "_-.".contains(c)))
        .then_some(name)
    }

    // A public tool name is a registration, not a call to a same-named method.
    // Require one local handler and a resolved call from it to the mapped recipient.
    pub(super) fn tool_handler(&self, evidence: &Evidence, tools: &[Row]) -> Option<Check> {
        if crate::flows::is_test(&self.file) {
            return None;
        }
        let channel = crate::flows::tool_channel(self.tool_name()?);
        let range = self.first..=self.last;
        let mut rows = tools.iter().filter(|row| {
            row.file == self.file
                && range.contains(&row.line)
                && row.data["alternatives"] == 1
                && row.data["channel"] == channel
        });
        let row = rows.next()?;
        let handler = row.to.as_ref()?;
        if rows.next().is_some() || handler.file != self.file || !range.contains(&handler.line) {
            return None;
        }
        let symbol = row.data["to"].as_str()?;
        if !self.owner_in(&self.origin, Some(symbol)) && !file_stem_in(&self.origin, &self.file) {
            return None;
        }
        let mut events = evidence.events.iter().filter(|e| {
            e.kind == "call"
                && e.resolved()
                && e.owner.as_deref() == Some(symbol)
                && e.owner_line == Some(u64::from(handler.line))
                && range.contains(&e.line)
                && self.targets(e)
        });
        let event = events.next()?;
        if events.next().is_some() {
            return None;
        }
        let mut check = self.observation(event, "review", "tool_handler");
        check.line = Some(row.line);
        check.proof = Some(format!(
            "L{} → {symbol} L{} → {} L{}",
            row.line, handler.line, event.name, event.line
        ));
        check.transfers = json!([channel, row.data["constant"], event.transfers]).to_string();
        Some(check)
    }

    pub(super) fn route(&self) -> Option<(&str, &str)> {
        let mut words = self.edge.contract.split_whitespace();
        let verb = words.next()?;
        let path = words.next()?;
        (matches!(
            verb,
            "GET" | "POST" | "PUT" | "DELETE" | "PATCH" | "HEAD" | "OPTIONS"
        ) && path.starts_with('/'))
        .then_some((verb, path))
    }

    pub(super) fn http_evidence(&self, http: Option<&(Vec<Row>, Vec<Row>)>) -> Option<Check> {
        let (verb, path) = self.route()?;
        let (links, routes) = http?;
        let channel = crate::flows::http_channel(verb, path);
        let here = |row: &&Row| {
            row.file == self.file
                && (self.first..=self.last).contains(&row.line)
                && row.data["channel"] == channel
                && row.data["alternatives"] == 1
        };
        let mut pairs = links.iter().filter(here).filter(|r| {
            r.to.as_ref()
                .is_some_and(|t| roles(&self.target).any(|role| in_file(&t.file, role)))
        });
        let (row, evidence, proof) = if let Some(row) = pairs.next() {
            if pairs.next().is_some() {
                return None;
            }
            let to = row.to.as_ref()?;
            (
                row,
                "http_link",
                format!("HTTP {verb} · {} → {}:{}", row.file, to.file, to.line),
            )
        } else {
            let row = routes.iter().find(here)?;
            let label = if row.data["terminal"] == true {
                row.label.clone()
            } else {
                format!("HTTP {verb} · {}", row.label)
            };
            (row, "http_route", label)
        };
        Some(Check {
            status: "review",
            evidence,
            line: Some(row.line),
            proof: Some(proof),
            transfers: channel,
        })
    }

    pub(super) fn reason_for(&self, data: Option<&Evidence>) -> &'static str {
        match self.check.evidence {
            "participants" => "Совпали участники, операция, тип связи и строки",
            "external_call" => "Компилятор распознал внешнее объявление. Исходник цели недоступен",
            "modeled_write" => {
                "Распознан способ изменения коллекции. Фактическая запись не проверена"
            }
            "unverified_target" => "Не удалось сверить адрес вызова с актуальным объявлением",
            "registered_call" => {
                "В зарегистрированном обработчике найден вызов получателя. Выбор инструмента во время исполнения неизвестен"
            }
            "endpoint_call" => {
                "В теле обработчика маршрута найден вызов получателя. Запрос и ответ во время исполнения не проверены"
            }
            "handler_call" => {
                "В обработчике исключения найден вызов получателя. Возникновение исключения и выбор ветви не проверены"
            }
            "parameter_write" => {
                "В теле метода параметр присваивается полю получателя. Сохранение состояния не проверено"
            }
            "event_binding" => {
                "Публикация и подписка ссылаются на одно объявление события. Экземпляр и доставка неизвестны"
            }
            "implementation_call" => {
                "В теле реализации метода интерфейса найден статический вызов цели. Условия выполнения и выбор экземпляра не проверены"
            }
            "result_branches" => {
                "Все найденные выходы возвращают значение, включая возможный null. Видно получение результата, выбор ветви неизвестен"
            }
            "file_replace" => {
                "Найдены запись параметра и перенос того же файла. Успех операции неизвестен"
            }
            "write_effect" => {
                "В теле вызванного метода найдены присваивания из параметров. Условия прохода и сохранение состояния не подтверждены"
            }
            "write_route" => {
                "Аргумент передан через параметр к записи поля. Проверьте ветвь и сохранение состояния"
            }
            "event_route" => {
                "Найдены публикация, подписка и обработчик. Доставка зависит от активной подписки"
            }
            "incoming_call" => {
                "Входящий вызов проверен у вызывающего метода и у объявления получателя"
            }
            "result_binding" => {
                "Видны возврат в вызываемом методе и получение результата у второго участника"
            }
            "target" => {
                "Получатель и операция совпали, источник или перегрузка не определены однозначно"
            }
            "effect_call" => {
                "Виден вызов между участниками, нужен результат записи или доставки события"
            }
            "target_operation" => {
                "Найден вызов получателя. Источник, запись или доставка события не подтверждены"
            }
            "http_link" => {
                "Запрос и обработчик связаны по HTTP-методу и пути, доставка не проверена"
            }
            "http_route" => "Найдена регистрация HTTP-маршрута, вызов клиента не установлен",
            "declaration_detail" => "Найдено объявление метода, нужен вызов между участниками",
            "operation_detail" => {
                "Видна отдельная операция, связь между участниками не установлена"
            }
            "ordered_operations" => {
                "Найдена последовательность внутри метода, весь переход требует проверки"
            }
            "ordered_fragment" => "Порядок части операций совпал, есть пропуски",
            "error_detail" => "Найдена локальная ошибка, передача получателю не установлена",
            "result_site" => "В коде получателя видно использование результата вызова",
            "result_alternatives" => {
                "Видны разные выходы из метода. Сверьте ветвь и получателя результата"
            }
            "tool_handler" => {
                "Найдены регистрация, обработчик и вызов получателя. Выполнение инструмента не проверено"
            }
            "event_detail" => "Совпали события одного типа внутри метода, доставка не проверена",
            "member_detail" => "Найдены чтения указанных полей одного типа, порядок не проверен",
            "member_site" => {
                "В коде участника найдено чтение поля. Доставка и порядок не проверены"
            }
            "return_detail" => "Найдено возвращаемое значение, получатель не установлен",
            "yield_detail" => "Виден yield указанного значения, получение и порядок не проверены",
            "participant_call" => "Виден вызов внутри участника, переход и порядок не проверены",
            "instantiation" => {
                "Найдено создание экземпляра. Последующий вызов или передача объекта не подтверждены"
            }
            "local_fact" => {
                "Подтверждена операция в коде участника. Получатель или конечный эффект требуют проверки"
            }
            _ if self.check.status == "shifted" => {
                "Похожая операция есть только вне указанного диапазона"
            }
            _ if self.check.status == "invalid_range" => "Диапазон строк вне исходного файла",
            _ if self.check.status != "review" => {
                "Нужны актуальная карточка и исходный файл на заявленной ревизии"
            }
            _ => {
                let mut events = data
                    .into_iter()
                    .flat_map(|d| &d.events)
                    .filter(|e| (self.first..=self.last).contains(&e.line))
                    .peekable();
                if events.peek().is_none() {
                    "В указанных строках нет проиндексированных операций"
                } else if events.any(|e| e.kind == self.edge.kind) {
                    "Тип связи найден, операция или получатель не совпали с контрактом"
                } else {
                    "В указанных строках есть операции другого типа"
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::chain::tests::{event, fixture};

    #[test]
    fn qualified_participants_match_the_declaring_type_including_nested_scopes() {
        let mut call = event("call", "billing::Store::save", 4);
        call.destination = Some(("billing/store.rs".into(), 9));
        call.owner = Some("app::Shop::Handler::submit@3.8".into());
        let (mut step, evidence) = fixture("save()", vec![call]);
        step.edge.kind = "call".into();
        step.origin = "Other · app.Shop.Handler".into();
        step.target = "Backup / billing::Store".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "matched");
        for wrong in [
            "app.Shop",
            "other.Shop.Handler",
            "Shop.Handler",
            "app.Shop.Other",
        ] {
            step.origin = wrong.into();
            assert_ne!(
                step.check_evidence(&evidence, None).coverage(),
                "matched",
                "{wrong}"
            );
        }
        step.origin = "Handler".into();
        for wrong in [
            "other.Store",
            "illing.Store",
            "Store.save",
            "billing/store",
            "billing",
        ] {
            step.target = wrong.into();
            assert_ne!(
                step.check_evidence(&evidence, None).coverage(),
                "matched",
                "{wrong}"
            );
        }
    }

    #[test]
    fn scoped_entry_point_is_owned_by_the_indexed_type() {
        let mut call = event("call", "Store.save", 4);
        call.owner = Some("App::<Main>$::init".into());
        call.destination = Some(("Store.cs".into(), 10));
        let (mut step, evidence) = fixture("Store.save()", vec![call]);
        step.edge.kind = "call".into();
        step.file = "Setup.cs".into();
        step.origin = "App".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "matched");
        step.origin = "Setup".into();
        assert_ne!(step.check_evidence(&evidence, None).coverage(), "matched");
    }

    #[test]
    fn only_a_resolved_receiver_method_pair_can_shorten_a_site() {
        let mut call = event("call", "Store.save", 4);
        call.site = Some("other.store.save".into());
        let (mut step, mut evidence) = fixture("store.save()", vec![call]);
        step.edge.kind = "call".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        evidence.events[0].destination = Some(("store.ts".into(), 10));
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "matched");
        step.edge.contract = "other.store.save()".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "matched");
        evidence.events[0].site = Some("nested.other.store.save".into());
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        step.edge.contract = "other.save()".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
    }

    #[test]
    fn a_qualified_operation_cannot_drop_part_of_the_namespace() {
        let mut call = event("call", "other::billing::Store::save", 4);
        call.destination = Some(("src/store.rs".into(), 9));
        let (mut step, evidence) = fixture("billing.Store.save()", vec![call]);
        step.edge.kind = "call".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        for contract in ["save()", "Store.save()", "other::billing::Store::save()"] {
            step.edge.contract = contract.into();
            assert_eq!(
                step.check_evidence(&evidence, None).coverage(),
                "matched",
                "{contract}"
            );
        }
    }

    #[test]
    fn a_file_stem_supports_only_a_unique_local_operation() {
        for file in ["Tools.cs", "src/Tools.ts", "src/Tools.py", "src/Tools.rs"] {
            let mut call = event("call", "Inventory.fetch", 4);
            call.destination = Some(("inventory.ts".into(), 5));
            let (mut step, mut evidence) = fixture("Inventory.fetch()", vec![call]);
            step.file = file.into();
            step.target = "Other · Tools".into();
            step.origin = "Client".into();
            let check = step.check_evidence(&evidence, None);
            assert_eq!(check.evidence, "participant_call", "{file}");
            assert_eq!(check.coverage(), "partial");
            step.origin = "Tools".into();
            step.target = "Inventory".into();
            step.edge.kind = "call".into();
            assert_ne!(step.check_evidence(&evidence, None).coverage(), "matched");
            step.target = "Catalog".into();
            let mut other = event("call", "Inventory.fetch", 6);
            other.owner = Some("Other::submit".into());
            other.destination = Some(("inventory.ts".into(), 9));
            evidence.events.push(other);
            assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
            evidence.events.pop();
            step.origin = "OtherTools".into();
            assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        }
    }

    #[test]
    fn an_unscoped_callback_can_only_witness_a_call_in_the_explicit_file() {
        let mut call = event("call", "update", 4);
        call.destination = Some(("ui/view.js".into(), 10));
        call.owner_line = None;
        call.owner = None;
        let (mut step, mut evidence) = fixture("update()", vec![call]);
        step.origin = "view.js".into();
        step.file = "ui/view.js".into();
        let check = step.check_evidence(&evidence, None);
        assert_eq!(check.evidence, "participant_call");
        assert_eq!(check.coverage(), "partial");
        step.origin = "view".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        step.origin = "ui/view.js".into();
        evidence.events[0].destination = Some(("other/view.js".into(), 10));
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
    }

    #[test]
    fn construction_is_never_an_ordinary_call() {
        let mut create = event("instantiates", "Store", 4);
        create.destination = Some(("store.ts".into(), 5));
        let (step, _) = fixture("new Store()", vec![]);
        assert!(step.participant_call(&create));
        assert!(!create.named_in(&["Store"]));
        assert!(!event("call", "Other.Store", 4).named_in(&["new Store()"]));
    }

    #[test]
    fn a_unique_call_to_the_target_only_confirms_the_operation() {
        let mut call = event("call", "Store.record", 4);
        call.destination = Some(("store.ts".into(), 5));
        let (mut step, mut evidence) = fixture("Submitted → record(value)", vec![call]);
        step.origin = "Publisher".into();
        for kind in ["event", "write"] {
            step.edge.kind = kind.into();
            let check = step.check_evidence(&evidence, None);
            assert_eq!(check.evidence, "target_operation");
            assert_eq!(check.coverage(), "partial");
            assert_eq!(check.line, Some(4));
        }
        for invalid in ["record", "Other.record(x)", "dispatch(record(x))"] {
            step.edge.contract = invalid.into();
            assert_eq!(
                step.check_evidence(&evidence, None).coverage(),
                "none",
                "{invalid}"
            );
        }
        step.edge.contract = "record(value)".into();
        let mut overload = event("call", "Store.record", 7);
        overload.destination = Some(("store.ts".into(), 15));
        evidence.events.push(overload);
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        evidence.events.pop();
        step.last = 3;
        assert_ne!(step.check_evidence(&evidence, None).coverage(), "partial");
        step.last = 8;
        step.target = "OtherStore".into();
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        step.target = "Store".into();
        evidence.events[0].owner_line = None;
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
        evidence.events[0].owner_line = Some(2);
        evidence.events[0].destination = None;
        assert_eq!(step.check_evidence(&evidence, None).coverage(), "none");
    }

    #[test]
    fn local_observations_explain_what_is_known_even_without_a_call() {
        let (mut step, _) = fixture("new Store()", vec![]);
        step.check = super::Check::status("review");
        let unknown = step.reason_for(None);
        step.check.evidence = "instantiation";
        let creation = step.reason_for(None);
        assert_ne!(creation, unknown);
        step.check.evidence = "local_fact";
        assert_ne!(step.reason_for(None), unknown);
        assert_ne!(step.reason_for(None), creation);
    }
}
