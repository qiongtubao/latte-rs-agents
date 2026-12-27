//! Evidence disputes are bound to a single review snapshot by the checkpoint
//! digest. No reviewer-supplied explanation can authorize an edit.
use super::*;

// Initial submissions have no dispute IDs yet. Keep the draft outside the
// evidence catalog so draft text can never be cited as source material.
pub(crate) struct Snapshot {
    targets: Option<Value>,
    vars: HashMap<String, String>,
}

impl Snapshot {
    pub(crate) fn bind(vars: &HashMap<String, String>) -> Option<std::sync::Arc<Self>> {
        Some(std::sync::Arc::new(Self {
            targets: article_repair::review_targets(
                vars.get("article_draft")?,
                vars.get("material")?,
            ),
            vars: HashMap::from([
                ("article_draft".into(), vars.get("article_draft")?.clone()),
                ("material".into(), vars.get("material")?.clone()),
            ]),
        }))
    }

    // A quote can narrow an initial glossary finding, never widen one.
    // Count frozen entries too, so duplicates cannot redirect a correction.
    pub(super) fn term_owner(&self, quote: &str) -> Option<String> {
        let draft: Value = decode(&self.vars["article_draft"]).ok()?;
        let mut matches = draft["terms"].as_object()?.iter().filter(|(key, value)| {
            key.as_str() == quote || value.as_str().is_some_and(|text| text.contains(quote))
        });
        let (key, _) = matches.next()?;
        let target = format!("terms.{key}");
        (matches.next().is_none()
            && self.targets.as_ref()?.as_array()?.iter().any(|t| t == &target))
            .then_some(target)
    }

    pub(crate) fn decode_initial(&self, raw: &str, material: &Value) -> Result<String, String> {
        decode_payload(raw, Some(material), true, Some(self))
    }

    pub(crate) fn parameters(&self, material: Option<&Value>) -> Value {
        let mut schema = parameters(material);
        if let Some(targets) = &self.targets {
            let item = &mut schema["properties"]["findings"]["items"];
            if let Some(branches) = material.and_then(|m| catalog::citation_branches(m, targets)) {
                item["anyOf"] = branches;
            }
            let field = &mut item["properties"]["target"];
            field["enum"] = targets.clone();
            field["description"] = json!("当前稿件可编辑字段");
            let allowed: Vec<_> = targets.as_array().into_iter().flatten()
                .filter_map(Value::as_str)
                .filter(|key| polish::supports_target(key))
                .collect();
            let advice = &mut schema["properties"]["advisories"];
            if allowed.is_empty() {
                advice["maxItems"] = json!(0);
            } else {
                advice["items"]["properties"]["target"]["enum"] = json!(allowed);
            }
        }
        schema
    }

    // A verified, writable rejection already requires another review after
    // repair. Never spend a second model turn just to restate that rejection.
    pub(crate) fn check_initial(
        &self,
        original: String,
        can_correct: bool,
    ) -> Result<String, String> {
        if original.starts_with("VERDICT: PASS\n")
            || !(original.contains("notes.") || original.contains("terms."))
        {
            return Ok(original);
        }
        let items = parse(&original).ok_or("无法定位审阅意见")?;
        let mut kept = Vec::new();
        let source: Material = decode(&self.vars["material"])?;
        let draft: Value = decode(&self.vars["article_draft"])?;
        let mut blocked = BTreeSet::new();
        for f in items {
            // An out-of-scope citation hides its destination in the dispute.
            // Check that original target before spending the shared recheck.
            let dispute = disputed(&f);
            let target = dispute.as_ref().map_or(&f.target, |(_, key)| key);
            if !f.reason.starts_with("[STYLE]")
                && (generated_term(&source, &draft, target)
                    || (derived_line(&source, &draft, target).is_some()
                        && (dispute.is_some() || quoted_owner(&source, &draft, &f.reason).is_none())))
            {
                blocked.insert(target.clone());
            } else {
                kept.push(f);
            }
        }
        if blocked.is_empty() {
            return Ok(original);
        }
        if kept.is_empty() {
            if !can_correct {
                return Ok(original);
            }
            return Err(format!("{} 是按当前源码生成的只读讲解，不能原地修订。请核实可编辑字段，无新增问题时 findings 填空数组。", json!(blocked)));
        }

        // Preserve the entire submission for adjudication if any sibling
        // is disputed, changes scope, or fails the normal writer gate.
        let combined = canonical_receipt(kept).ok_or("无法合并同轮审阅意见")?;
        let mut gate = evidence::EvidenceReview::for_template(evidence::FORMAT, false);
        gate.track_disputes = true;
        if let Ok(Some(verified)) = gate.assess(&self.vars, &combined) {
            if verified == combined
                && article_repair::check_rejection(
                    &combined, &self.vars["material"], &self.vars["article_draft"],
                ).as_deref() == Ok(combined.as_str())
            {
                return Ok(combined);
            }
        }
        Ok(original)
    }
}

fn generated_term(m: &Material, draft: &Value, target: &str) -> bool {
    target.starts_with("terms.") && article_repair::generated_target(target, m, draft)
}

const PENDING: &str = "_pending_review_scope";
const READ_ONLY: &str = "_review_read_only_targets";
const CONFLICT: &str = "[GAP] 阻断意见与非阻断声明矛盾，需核实是否存在实质缺陷 ";
const MARK: &str = "[GAP] 越界证据待复核 ";
const SUFFIX: &str = "\nSCOPE_RESOLUTIONS: ";

#[derive(Default)]
pub(crate) struct Ledger {
    open: BTreeMap<String, String>,
    read_only: BTreeSet<String>,
    challenged: BTreeMap<String, String>,
}

fn identity(f: &Finding) -> String {
    let key = json!([f.target, f.reason]);
    publication::sha256(key.to_string().as_bytes())[..16].to_owned()
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct Resolution {
    id: String,
    // Zero withdraws, otherwise one-based position in this review's findings.
    finding: usize,
    reason: String,
}

// Keep the receipt and checkpoint format stable. Read the keyed wire
// representation without going through Value, which collapses duplicate IDs.
pub(super) fn read_resolutions<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<Vec<Resolution>>, D::Error> {
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Decision {
        finding: usize,
        reason: String,
    }

    struct Rows;
    impl<'de> serde::de::Visitor<'de> for Rows {
        type Value = Vec<Resolution>;

        fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("以待复核编号为键的裁决对象")
        }

        fn visit_seq<A: serde::de::SeqAccess<'de>>(self, rows: A) -> Result<Self::Value, A::Error> {
            // Old submissions used an array of {id, finding, reason}.
            Vec::deserialize(serde::de::value::SeqAccessDeserializer::new(rows))
        }

        fn visit_map<A: serde::de::MapAccess<'de>>(
            self,
            mut map: A,
        ) -> Result<Self::Value, A::Error> {
            let mut rows = Vec::new();
            while let Some((id, Decision { finding, reason })) =
                map.next_entry::<String, Decision>()?
            {
                rows.push(Resolution {
                    id,
                    finding,
                    reason,
                });
            }
            Ok(rows)
        }
    }
    deserializer.deserialize_any(Rows).map(Some)
}

fn dispute_id(item: &Item, target: &str) -> String {
    let key = json!([
        target,
        item.kind,
        item.quote,
        item.evidence,
        item.impact,
        item.suggestion
    ]);
    publication::sha256(key.to_string().as_bytes())[..16].to_owned()
}

pub(super) fn conflicting_disposition(item: &Item, target: &str) -> Finding {
    let id = dispute_id(item, target);
    Finding {
        target: SCOPE_DISPUTE.into(),
        reason: format!("{CONFLICT}{}", json!({"id":id,"target":target})),
    }
}

pub(super) fn dispute(item: &Item, target: &str, ids: Vec<String>) -> String {
    let id = dispute_id(item, target);
    format!("{MARK}{}", json!({"id":id,"target":target,"outside":ids}))
}

const UNLOCATED: &str = "[GAP] 无法定位的审阅意见 ";

pub(super) fn unlocated(position: usize, raw: &str) -> Finding {
    let digest = publication::sha256(raw.as_bytes());
    Finding {
        target: "findings".into(),
        reason: format!(
            "{UNLOCATED}{}",
            json!({"position":position,"digest":digest})
        ),
    }
}

fn disputed(f: &Finding) -> Option<(String, String)> {
    if f.target == "findings" {
        let data: Value = serde_json::from_str(f.reason.strip_prefix(UNLOCATED)?).ok()?;
        let pos = data["position"].as_u64()?;
        return Some((identity(f), format!("findings[{pos}]")));
    }
    if f.target != SCOPE_DISPUTE {
        return None;
    }
    let data: Value = serde_json::from_str(
        f.reason
            .strip_prefix(MARK)
            .or_else(|| f.reason.strip_prefix(CONFLICT))?,
    )
    .ok()?;
    Some((
        data["id"].as_str()?.to_owned(),
        data["target"].as_str()?.to_owned(),
    ))
}

impl Ledger {
    pub(in crate::code2book::article_findings) fn challenge(&mut self, f: &Finding) {
        if f.target != SCOPE_DISPUTE && f.target != "findings" {
            self.challenged.insert(identity(f), f.target.clone());
        }
    }

    // Only called after split validates the entire decision set. Rebuild
    // pending work from failed checks, keeping the original ID on a retry.
    pub(crate) fn observe(&mut self, response: &str) {
        let (body, decisions) = response
            .rsplit_once(SUFFIX)
            .map(|(body, raw)| {
                (
                    body,
                    serde_json::from_str::<Vec<Resolution>>(raw).unwrap_or_default(),
                )
            })
            .unwrap_or((response, Vec::new()));
        let mut next = std::mem::take(&mut self.challenged);
        for (i, f) in parse(body).unwrap_or_default().into_iter().enumerate() {
            // Older checkpoints combined zero-based positions in one
            // placeholder. Split them only when replaying that exact format.
            if f.target == "findings" {
                if let Some(indices) = f
                    .reason
                    .strip_prefix("[GAP] 审阅意见格式有误，需独立复核。数组下标：")
                    .and_then(|s| serde_json::from_str::<Vec<usize>>(s).ok())
                {
                    for pos in indices.into_iter().filter_map(|i| i.checked_add(1)) {
                        let marker = unlocated(pos, &f.reason);
                        next.insert(identity(&marker), format!("findings[{pos}]"));
                    }
                    continue;
                }
            }
            let item = disputed(&f).or_else(|| {
                let id = identity(&f);
                next.remove(&id).map(|target| (id, target))
            });
            if let Some((id, target)) = item {
                let original = decisions
                    .iter()
                    .find(|d| d.finding == i + 1 && self.open.get(&d.id) == Some(&target));
                next.insert(original.map_or(id, |d| d.id.clone()), target);
            }
        }
        // Never retire a pending decision on an unparseable retry.
        if !next.is_empty() || !decisions.is_empty() {
            self.open = next;
        }
    }

    // Recompute ownership on both live review and replay. A line number alone
    // cannot distinguish an engine annotation from a handwritten note.
    pub(crate) fn observe_bound(&mut self, response: &str, vars: &HashMap<String, String>) {
        self.observe(response);
        self.read_only.clear();
        if self.open.is_empty() {
            return;
        }
        let Some(m) = vars
            .get("material")
            .and_then(|v| decode::<Material>(v).ok())
        else {
            return;
        };
        let Some(draft) = vars
            .get("article_draft")
            .and_then(|v| decode::<Value>(v).ok())
        else {
            return;
        };
        self.read_only.extend(
            self.open
                .values()
                .filter(|target| generated_term(&m, &draft, target)
                    || derived_line(&m, &draft, target).is_some())
                .cloned(),
        );
    }

    pub(crate) fn material(
        &self,
        mut m: Option<std::sync::Arc<Value>>,
    ) -> Option<std::sync::Arc<Value>> {
        if !self.open.is_empty() {
            let value = std::sync::Arc::make_mut(m.as_mut()?);
            value[PENDING] = json!(self.open);
            value[READ_ONLY] = json!(self.read_only);
        }
        m
    }

    pub(crate) fn prompt(&self, reason: String, vars: &HashMap<String, String>) -> String {
        if self.open.is_empty() {
            return reason;
        }
        let material: Value = vars
            .get("material")
            .and_then(|s| serde_json::from_str(s).ok())
            .unwrap_or_default();
        let options: BTreeMap<_, _> = self
            .open
            .values()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .map(|target| (target, catalog::scoped_options(&material, target)))
            .collect();
        let (withdraw, editable): (BTreeMap<_, _>, BTreeMap<_, _>) = self
            .open
            .iter()
            .partition(|(_, target)| withdrawal_only(target, &self.read_only));
        let restricted = if withdraw.is_empty() {
            String::new()
        } else {
            format!("只读或缺少可信目标的编号和字段 {} 仅可撤销（finding=0，说明理由），不能列入 findings。其他可编辑字段的问题另列。", json!(withdraw))
        };
        format!("{reason}\n{restricted}可更正的编号和字段 {}。除通用源码外，各字段可用的专属证据 {}。resolutions 对象以每个待复核编号为键，值包含 finding 和 reason。撤销填 0 并说明理由，改正证据填本次 findings 中同字段的问题序号（从 1 开始）。",json!(editable),json!(options))
    }

    pub(crate) fn pending(&self) -> bool {
        !self.open.is_empty()
    }

    // Revalidate even on replay or a transport that skipped tool validation.
    pub(crate) fn split<'a>(&self, response: &'a str) -> Result<&'a str, String> {
        let Some((body, raw)) = response.rsplit_once(SUFFIX) else {
            return if self.pending() {
                Err("仍有审阅意见未逐条裁决".into())
            } else {
                Ok(response)
            };
        };
        let decisions: Vec<Resolution> =
            serde_json::from_str(raw).map_err(|_| "裁决记录格式错误")?;
        validate(&self.open, &decisions, body, &self.read_only)?;
        Ok(body)
    }
}

fn read_only_targets(material: Option<&Value>) -> BTreeSet<String> {
    material
        .and_then(|m| m[READ_ONLY].as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str().map(str::to_owned))
        .collect()
}

fn withdrawal_only(target: &str, read_only: &BTreeSet<String>) -> bool {
    target.starts_with("findings[") || read_only.contains(target)
}

// JSON Schema maxLength counts Unicode scalar values, not UTF-8 bytes.
const MAX_REASON_CHARS: usize = 1024;

fn validate(
    pending: &BTreeMap<String, String>,
    decisions: &[Resolution],
    body: &str,
    read_only: &BTreeSet<String>,
) -> Result<(), String> {
    if pending.is_empty() {
        return Err("没有待复核意见".into());
    }
    if pending.len() != decisions.len() {
        let missing: Vec<_> = pending
            .keys()
            .filter(|id| !decisions.iter().any(|d| &d.id == *id))
            .collect();
        return Err(format!(
            "裁决数量与待复核意见不一致，缺少编号 {}",
            json!(missing)
        ));
    }
    let items = parse(body).unwrap_or_default();
    for item in &items {
        let target = disputed(item).map_or_else(|| item.target.clone(), |(_, field)| field);
        if read_only.contains(&target) {
            return Err(format!("{target} 是源码生成的只读讲解，无法原地修订。请移除此项，撤销填 0 并说明理由，可编辑字段的问题须另列。"));
        }
    }
    let mut seen = BTreeSet::new();
    let mut bound = BTreeSet::new();
    for d in decisions {
        let target = pending.get(&d.id).ok_or("未知的复核编号")?;
        if !seen.insert(&d.id) {
            return Err(format!("复核编号重复：{}", d.id));
        }
        line("reason", &d.reason)?;
        let chars = d.reason.chars().count();
        if chars > MAX_REASON_CHARS {
            return Err(format!(
                "复核编号 {} 的 reason 有 {chars} 个字符，最多允许 {MAX_REASON_CHARS} 个字符",
                d.id
            ));
        }
        if d.finding == 0 {
            continue;
        }
        if target.starts_with("findings[") {
            return Err(format!("{} 没有可信目标字段，不能直接授权修改", d.id));
        }
        if !bound.insert(d.finding)
            || !items.get(d.finding - 1).is_some_and(|f| {
                (&f.target == target
                    && (f.reason.starts_with("[FACT]") || f.reason.starts_with("[GAP]")))
                    || disputed(f).is_some_and(|(_, field)| &field == target)
            })
        {
            return Err(format!("{} 必须对应一个独立的 {target} 问题", d.id));
        }
    }
    Ok(())
}

pub(crate) fn resolving(material: Option<&Value>) -> bool {
    material.is_some_and(|m| m.get(PENDING).is_some())
}

pub(crate) fn parameters(material: Option<&Value>) -> Value {
    let mut schema = super::parameters();
    if let Some(pending) = material.and_then(|m| m[PENDING].as_object()) {
        schema["required"]
            .as_array_mut()
            .expect("review schema required keys")
            .push(json!("resolutions"));
        let read_only = read_only_targets(material);
        let mut properties = serde_json::Map::new();
        for (id, target) in pending {
            let finding = if target
                .as_str()
                .is_some_and(|t| withdrawal_only(t, &read_only))
            {
                json!({"type":"integer","enum":[0]})
            } else {
                json!({"type":"integer","description":"撤销填 0，否则填同字段问题序号，从 1 开始"})
            };
            properties.insert(id.clone(), json!({
                "type":"object","additionalProperties":false,"required":["finding","reason"],
                "properties":{"finding":finding, "reason":{"type":"string","maxLength":MAX_REASON_CHARS,"description":"本条裁决的依据"}}
            }));
        }
        schema["properties"]["resolutions"] = json!({
            "type":"object","additionalProperties":false,
            "required":pending.keys().collect::<Vec<_>>(), "properties":properties
        });
    }
    schema
}

pub(super) fn attach(
    body: String,
    material: Option<&Value>,
    rows: Option<Vec<Resolution>>,
) -> Result<String, String> {
    let Some(map) = material.and_then(|m| m.get(PENDING)) else {
        return if rows.is_none() {
            Ok(body)
        } else {
            Err("当前没有待裁决意见".into())
        };
    };
    let pending: BTreeMap<String, String> = serde_json::from_value(map.clone()).map_err(|_| "待复核清单无效")?;
    let mut rows = rows.ok_or("缺少逐条复核结果 resolutions")?;
    let read_only = read_only_targets(material);
    // Only canonicalize an out-of-range ordinal in a fresh submission.
    // Never reinterpret withdrawals, valid positions or stored receipts.
    if let Some(items) = parse(&body) {
        for row in &mut rows {
            if row.finding <= items.len() {
                continue;
            }
            let Some(target) = pending.get(&row.id) else { continue };
            if withdrawal_only(target, &read_only)
                || pending.values().filter(|field| *field == target).count() != 1
            {
                continue;
            }
            let mut matching = items.iter().enumerate().filter(|(_, f)| &f.target == target);
            if let Some((index, _)) = matching.next() {
                if matching.next().is_none() {
                    row.finding = index + 1;
                }
            }
        }
    }
    validate(&pending, &rows, &body, &read_only)?;
    Ok(format!("{body}{SUFFIX}{}", json!(rows)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_fix_unique_out_of_range_bindings_before_sealing() {
        let mut ledger = Ledger::default();
        ledger.open.insert("q".into(), "self_check".into());
        let build = |targets: &[&str], position: usize| {
            let findings = targets.iter().enumerate().map(|(i, field)| Finding {
                target: field.to_string(),
                reason: format!("[FACT] 需要更正第 {i} 处"),
            }).collect::<Vec<_>>();
            let body = receipt(&findings).unwrap();
            let material = ledger.material(Some(std::sync::Arc::new(json!({})))).unwrap();
            let rows = vec![Resolution { id: "q".into(), finding: position, reason: "核实".into() }];
            attach(body, Some(&material), Some(rows))
        };
        let fields = ["answer", "self_check"];
        let fixed = build(&fields, 8).unwrap();
        assert_eq!(fixed, build(&fields, 2).unwrap());
        assert!(ledger.split(&fixed).is_ok());
        assert!(ledger.split(&fixed.replace(r#""finding":2"#, r#""finding":8"#)).is_err());
        assert!(build(&fields, 1).is_err());
        assert!(build(&["self_check", "self_check"], 8).is_err());
        assert!(build(&["answer"], 8).is_err());
        assert!(build(&fields, 0).unwrap().contains(r#""finding":0"#));
    }

    #[test]
    fn reason_limit_matches_schema_on_submit_and_replay() {
        let mut ledger = Ledger::default();
        ledger.open.insert("r0".into(), "recap".into());
        let material = ledger.material(Some(std::sync::Arc::new(json!({})))).unwrap();
        let schema = parameters(Some(&material));
        let reason = &schema["properties"]["resolutions"]["properties"]["r0"]["properties"]["reason"];
        assert_eq!(reason["maxLength"], MAX_REASON_CHARS);
        let submit = |text: &str| {
            decode_bound_review(
                &json!({"summary":"依据","findings":[],"advisories":[],
                    "resolutions":{"r0":{"finding":0,"reason":text}}}).to_string(),
                &material,
            )
        };
        let full = "核🦀".repeat(MAX_REASON_CHARS / 2);
        let receipt = submit(&full).unwrap();
        assert!(ledger.split(&receipt).is_ok());
        let over = format!("{full}对");
        for err in [
            submit(&over).unwrap_err(),
            ledger.split(&receipt.replace(&full, &over)).unwrap_err(),
        ] {
            assert!(err.contains("r0") && err.contains("1025") && !err.contains("重复"));
        }
    }

    #[test]
    fn mixed_review_requires_even_the_withdrawal_only_decision() {
        let mut ledger = Ledger::default();
        for (i, target) in [
            "notes.5",
            "example_reason",
            "answer",
            "example_input",
            "notes.4",
            "recap",
        ]
        .iter()
        .enumerate()
        {
            ledger.open.insert(format!("r{i}"), target.to_string());
        }
        ledger.read_only.insert("notes.5".into());
        let material = ledger
            .material(Some(std::sync::Arc::new(json!({}))))
            .unwrap();
        let schema = parameters(Some(&material));
        assert_eq!(
            schema["properties"]["resolutions"]["required"],
            json!(["r0", "r1", "r2", "r3", "r4", "r5"])
        );
        let submit = |rows: &Value| {
            decode_bound_review(
                &json!({"summary":"依据","findings":[],"advisories":[],"resolutions":rows})
                    .to_string(),
                &material,
            )
        };
        let mut rows = json!({});
        for i in 1..6 {
            rows[format!("r{i}")] = json!({"finding":0,"reason":"已核对"});
        }
        assert!(submit(&rows).unwrap_err().contains("r0"));
        rows["r0"] = json!({"finding":0,"reason":"只读讲解"});
        let receipt = submit(&rows).unwrap();
        assert!(ledger.split(&receipt).unwrap().starts_with("VERDICT: PASS"));
        let duplicate = json!({"summary":"依据","findings":[],"advisories":[],"resolutions":rows})
            .to_string()
            .replace(r#""r1""#, r#""r0""#);
        assert!(
            decode_bound_review(&duplicate, &material)
                .unwrap_err()
                .contains("重复")
        );
    }

    #[test]
    fn read_only_resolution_is_restricted_on_submit_and_replay() {
        let mut ledger = Ledger::default();
        ledger.open.insert("p1".into(), "notes.2".into());
        ledger.open.insert("p2".into(), "body".into());
        ledger.read_only.insert("notes.2".into());
        let material = ledger
            .material(Some(std::sync::Arc::new(json!({}))))
            .unwrap();
        let schema = parameters(Some(&material));
        let decisions = &schema["properties"]["resolutions"];
        assert_eq!(decisions["required"], json!(["p1", "p2"]));
        assert_eq!(decisions["additionalProperties"], false);
        assert_eq!(
            decisions["properties"]["p1"]["properties"]["finding"]["enum"],
            json!([0])
        );
        assert!(
            decisions["properties"]["p2"]["properties"]["finding"]
                .get("enum")
                .is_none()
        );
        let body = receipt(&[Finding {
            target: SCOPE_DISPUTE.into(),
            reason: format!(
                "{MARK}{}",
                json!({"id":"p1","target":"notes.2","outside":["@out"]})
            ),
        }])
        .unwrap();
        let rows = json!([{"id":"p1","finding":0,"reason":"只读"},{"id":"p2","finding":0,"reason":"核实无误"}]);
        assert!(ledger
            .split(&format!("{body}{SUFFIX}{rows}"))
            .unwrap_err()
            .contains("只读"));
        assert!(attach(
            body,
            Some(&material),
            Some(serde_json::from_value(rows.clone()).unwrap())
        )
        .unwrap_err()
        .contains("只读"));
        assert_eq!(
            ledger
                .split(&format!("VERDICT: PASS{SUFFIX}{rows}"))
                .unwrap(),
            "VERDICT: PASS"
        );
    }

    #[test]
    fn out_of_scope_citation_cannot_hide_a_read_only_note() {
        let (vars, _, _) = evidence::tests::generated_note_fixture();
        let snapshot = Snapshot::bind(&vars).unwrap();
        let raw = receipt(&[Finding {
            target: SCOPE_DISPUTE.into(),
            reason: format!(
                "{MARK}{}",
                json!({"id":"p1","target":"notes.2","outside":["@out"]})
            ),
        }])
        .unwrap();
        let error = snapshot
            .check_initial(raw.clone(), true)
            .unwrap_err();
        assert!(error.contains("notes.2") && error.contains("只读"));
        assert_eq!(
            snapshot
                .check_initial(raw.clone(), false)
                .unwrap(),
            raw
        );
    }

    #[test]
    fn legacy_indices_replay_as_separate_non_editable_disputes() {
        let raw = "VERDICT: REJECT\nTARGETS: [\"findings\"]\nfindings：[GAP] 审阅意见格式有误，需独立复核。数组下标：[0,2]";
        let mut ledger = Ledger::default();
        ledger.observe(raw);
        let before = ledger.open.clone();
        let fields = before.values().map(String::as_str).collect::<BTreeSet<_>>();
        assert_eq!(fields, BTreeSet::from(["findings[1]", "findings[3]"]));
        assert!(ledger.split("VERDICT: PASS").is_err());
        ledger.observe(raw);
        assert_eq!(ledger.open, before);
    }
}
