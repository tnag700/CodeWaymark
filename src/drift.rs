//! Compare only positive observations of the same pinned contract.
//! A missing or stale card is inconclusive, never proof that a call was removed.
use super::*;

#[derive(Default, Serialize)]
pub(super) struct Tracking {
    #[serde(skip)]
    pub(super) target: Option<&'static str>,
    #[serde(skip)]
    pub(super) arguments: Option<&'static str>,
    #[serde(skip)]
    local_unchanged: bool,
    #[serde(skip)]
    pub(super) relative_bindings: Option<String>,
    #[serde(skip)]
    pub(super) dependencies: BTreeMap<String, String>,
    #[serde(skip)]
    pub(super) event_context: Option<Value>,
    #[serde(skip)]
    pub(super) candidate: Option<(&'static str, Value)>,
    #[serde(skip)]
    pub(super) linked_pairs: Vec<[usize; 2]>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) link: Option<Value>,
    // A verified step without positive evidence is distinct from a step
    // which has never been checked (for example during initial indexing).
    #[serde(skip)]
    observed_key: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    baseline: Option<Baseline>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) drift: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(super) suggestion: Option<Value>,
}

#[derive(Serialize, Deserialize)]
struct Baseline {
    evidence: String,
    line: u32,
    proof_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    incoming_identity: Option<String>,
    analyzer: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    dependencies: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    proof: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    binding_hashes: Option<BTreeMap<String, String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    unique_destination: Option<(String, u64)>,
}

impl Check {
    fn fingerprint(&self) -> String {
        self.fingerprint_with(&self.transfers)
    }

    fn fingerprint_with(&self, transfers: &str) -> String {
        digest(json!([self.proof, transfers]).to_string().as_bytes())
    }

    // Keep only the generated operation label, never the source or raw arguments.
    fn operation(&self) -> Option<String> {
        let proof = self.proof.as_deref()?;
        let label = match self.evidence {
            "participants" | "target" | "none" => proof.split(" · ").next()?,
            _ => proof,
        };
        Some(label.chars().take(160).collect())
    }

    // The first transfer field is the analyzer's list of named bindings.
    // Keep hashes by parameter so removing a binding does not shift its neighbors.
    fn binding_hashes(&self) -> Option<BTreeMap<String, String>> {
        if self.evidence != "participants" {
            return None;
        }
        let transfers: Value = serde_json::from_str(&self.transfers).ok()?;
        Some(
            transfers[0]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(|binding| {
                    let name = binding["parameter"].as_str()?;
                    Some((name.to_owned(), digest(binding.to_string().as_bytes())))
                })
                .collect(),
        )
    }
}

impl Tracking {
    // Older baselines only describe the local operation. Compare their
    // complete original proof before appending newly available remote sites.
    pub(super) fn compare_local(&mut self, check: &Check) {
        self.local_unchanged = self.baseline.as_ref().is_some_and(|old| {
            old.evidence == check.evidence
                && check.line == Some(old.line)
                && check.fingerprint() == old.proof_hash
        });
    }

    // Keep a separate key for moving the external caller. The declaration
    // in the map can stay on its original line throughout the edit.
    fn incoming_identity(&self) -> Option<String> {
        let link = self.link.as_ref()?;
        let site = &link["site"];
        let target = &link["definition"];
        Some(digest(
            json!([
                site["file"],
                site["symbol"],
                target["file"],
                target["symbol"],
                self.relative_bindings.as_deref()?
            ])
            .to_string()
            .as_bytes(),
        ))
    }

    pub(super) fn missing_dependency(&self) -> bool {
        self.baseline.as_ref().is_some_and(|b| {
            b.dependencies.iter().any(|(path, old)| {
                self.dependencies.get(path).is_some_and(|current| {
                    !old.is_empty()
                        && (current.is_empty()
                            || (matches!(old.as_str(), "Roslyn" | "TypeScript") && current != old))
                })
            })
        })
    }

    pub(super) fn lost_analyzer(&self, analyzer: &str) -> bool {
        self.baseline.as_ref().is_some_and(|b| {
            matches!(b.analyzer.as_str(), "Roslyn" | "TypeScript") && analyzer != b.analyzer
        })
    }
}

fn strength(level: &str) -> u8 {
    match level {
        "participants"
        | "result_binding"
        | "incoming_call"
        | "implementation_call"
        | "result_branches"
        | "event_binding"
        | "registered_call"
        | "endpoint_call"
        | "parameter_write"
        | "handler_call" => 4,
        "target" => 3,
        "operation_detail"
        | "ordered_operations"
        | "ordered_fragment"
        | "error_detail"
        | "event_route"
        | "write_route"
        | "write_effect"
        | "return_detail"
        | "effect_call"
        | "http_link"
        | "http_route"
        | "member_detail"
        | "event_detail"
        | "result_site"
        | "result_alternatives" => 2,
        "declaration_detail" | "yield_detail" | "participant_call" | "tool_handler"
        | "local_fact" | "instantiation" | "target_operation" | "member_site" => 1,
        _ => 0,
    }
}

impl Audit {
    // The automatic check can run before a non-Git export has declared
    // its revision. Keep its temporary "unknown" report out of the reference set.
    fn reference_path(&self) -> Result<PathBuf, Failure> {
        let id = digest(
            json!([self.manifest, self.source_key()])
                .to_string()
                .as_bytes(),
        );
        safe(
            &self.root,
            &format!("{OUT}/.audit-v4-{}.baseline", &id[..24]),
        )
    }

    pub(super) fn restore_baselines(&mut self) -> Result<(), Failure> {
        let file = self.reference_path()?;
        if !file.exists() {
            return Ok(());
        }
        let mut baselines: BTreeMap<String, Option<Baseline>> =
            serde_json::from_slice(&fs::read(file)?)?;
        for step in &mut self.steps {
            let key = step.key(
                &self.manifest,
                self.source.as_deref(),
                self.actual.as_deref(),
            );
            if let Some(baseline) = baselines.remove(&key) {
                step.tracking.observed_key = Some(key);
                step.tracking.baseline = baseline;
            }
        }
        Ok(())
    }

    pub(super) fn save_baselines(&self) -> Result<(), Failure> {
        let rows: BTreeMap<_, _> = self
            .steps
            .iter()
            .filter_map(|s| Some((s.tracking.observed_key.as_ref()?, &s.tracking.baseline)))
            .collect();
        publish(&self.reference_path()?, &serde_json::to_vec(&rows)?)
    }

    pub(super) fn drift_counts(&self, flow: Option<&str>) -> BTreeMap<&'static str, usize> {
        let mut counts = BTreeMap::new();
        for step in &self.steps {
            if flow.is_none_or(|f| f == step.flow)
                && let Some(kind) = step.tracking.drift
            {
                *counts.entry(kind).or_default() += 1;
            }
        }
        counts
    }
}

impl Step {
    fn key(&self, manifest: &Path, source: Option<&str>, revision: Option<&str>) -> String {
        digest(
            json!([
                manifest,
                source,
                revision.map(str::to_ascii_lowercase),
                self.flow,
                self.origin,
                self.target,
                self.edge
            ])
            .to_string()
            .as_bytes(),
        )
    }

    pub(super) fn observe(
        &mut self,
        manifest: &Path,
        source: Option<&str>,
        revision: Option<&str>,
        analyzer: &str,
        destination: Option<&(String, u64)>,
    ) {
        let check = &self.check;
        let level = strength(check.evidence);
        let incoming_identity = self.tracking.incoming_identity();
        let local_unchanged = std::mem::take(&mut self.tracking.local_unchanged);
        if self.tracking.observed_key.is_none() {
            if matches!(
                check.status,
                "review" | "shifted" | "matched" | "invalid_range"
            ) {
                self.tracking.observed_key = Some(self.key(manifest, source, revision));
                if level > 0
                    && let Some(line) = check.line
                {
                    self.tracking.baseline = Some(Baseline {
                        evidence: check.evidence.to_owned(),
                        line,
                        proof_hash: check.fingerprint(),
                        incoming_identity,
                        proof: check.operation(),
                        binding_hashes: check.binding_hashes(),
                        unique_destination: destination.cloned(),
                        analyzer: analyzer.to_owned(),
                        dependencies: self.tracking.dependencies.clone(),
                    });
                }
            }
            return;
        }
        let Some(old) = &mut self.tracking.baseline else {
            return;
        };
        if old.incoming_identity.is_none()
            && incoming_identity.is_some()
            && old.proof_hash == check.fingerprint()
        {
            old.incoming_identity = incoming_identity.clone();
        }
        // A v0.7 baseline only has the hash. Recover the label solely from the
        // same observation, even if a different operation is seen first.
        if old.proof.is_none()
            && check.line == Some(old.line)
            && check.evidence == old.evidence
            && old.proof_hash == check.fingerprint()
        {
            old.proof = check.operation();
            old.binding_hashes = check.binding_hashes();
            old.unique_destination = destination.cloned();
        }
        self.tracking.drift = match check.status {
            "missing_source" | "invalid_range" => Some(check.status),
            "shifted" => Some("moved"),
            "review" if level == 0 => Some("lost"),
            "review" | "matched" => {
                if level < strength(&old.evidence) {
                    Some("weakened")
                } else if level > strength(&old.evidence) {
                    None
                } else if check.line != Some(old.line)
                    || (incoming_identity.is_some()
                        && old.incoming_identity == incoming_identity
                        && check.fingerprint() != old.proof_hash)
                {
                    Some("moved")
                } else if local_unchanged
                    && matches!(
                        check.evidence,
                        "result_alternatives" | "event_route" | "write_route" | "write_effect"
                    )
                    && old.evidence != check.evidence
                {
                    None
                } else {
                    // A route originally observed without local operations
                    // must still match its entire publication and subscription.
                    let same_route = old.evidence == "event_route"
                        && check.evidence == "event_route"
                        && self.tracking.link.as_ref().is_some_and(|link| {
                            check.fingerprint_with(&link.to_string()) == old.proof_hash
                        });
                    (!same_route && check.fingerprint() != old.proof_hash).then_some("changed")
                }
            }
            _ => None,
        };
    }

    pub(super) fn previous(&self) -> Value {
        self.tracking.baseline.as_ref().map_or(
            Value::Null,
            |b| json!({"evidence":b.evidence,"line":b.line}),
        )
    }

    pub(super) fn suggestion(&self, destination: Option<&(String, u64)>) -> Option<Value> {
        let check = &self.check;
        let reason = match self.tracking.drift {
            Some(drift) => drift,
            None if matches!(check.status, "matched" | "review" | "unchecked") => return None,
            None => check.status,
        };
        let old = self.tracking.baseline.as_ref();
        let before = old.map(|b| json!({"line":b.line, "proof":b.proof}));
        let mut tip = json!({"action":"manual_review", "reason":reason, "before":before,
            "after":{"line":check.line, "proof":check.operation()}});
        if let Some(previous) = old.and_then(|b| b.binding_hashes.as_ref())
            && let Some(current) = check.binding_hashes()
        {
            let changed: BTreeSet<_> = previous
                .keys()
                .chain(current.keys())
                .filter(|k| previous.get(*k) != current.get(*k))
                .collect();
            if !changed.is_empty() {
                tip["changed_bindings"] = json!(changed);
            }
        }
        if reason == "moved"
            && let (Some(b), Some(target), Some(line)) = (old, destination, check.line)
            && b.line != line
            && b.evidence == "participants"
            && b.proof_hash == check.fingerprint()
            && b.unique_destination.as_ref() == Some(target)
        {
            tip["action"] = json!("review_location");
            let (path, _) = self
                .edge
                .source
                .rsplit_once(':')
                .expect("validated map range");
            tip["candidate_source"] = json!(format!("{path}:{line}"));
        }
        Some(tip)
    }
}
