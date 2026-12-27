//! Fast-ack router (Phase 0+1): task registry digest + Tier-0/Tier-1
//! ingress routing. Zero LLM: deterministic rules first, then BM25-style
//! lexical scoring (reusing the tool-router tokenizer) with time decay.
//!
//! The router only decides where a message goes; it never does the work.
//! Low confidence asks the user instead of guessing — a mis-steer (b's
//! instruction landing in a) is worse than one extra question. Tier-2
//! (local-model judgement) and multi-intent splitting are Phase 2.

use chrono::{DateTime, Utc};
use std::collections::{HashMap, HashSet};

/// One registry row as the router / `/tasks` / prompt snapshot sees it.
/// `short_id` is the stable per-session `T<n>` label (chronological rank);
/// the UUID stays underneath.
#[derive(Debug, Clone, PartialEq)]
pub struct RegistryEntry {
    pub short_id: String,
    pub id: String,
    pub topic: String,
    pub digest: String,
    pub keywords: Vec<String>,
    pub status: String,
    pub progress: String,
    pub last_user_at: Option<DateTime<Utc>>,
    pub last_progress_at: Option<DateTime<Utc>>,
    pub enqueued_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
    pub parent_task_id: Option<String>,
}

impl RegistryEntry {
    pub fn is_active(&self) -> bool {
        matches!(
            self.status.as_str(),
            "queued" | "running" | "cancelling" | "queued_for_restart_resume"
        )
    }
    pub fn is_done(&self) -> bool {
        matches!(self.status.as_str(), "done" | "failed" | "cancelled")
    }
    fn last_activity(&self) -> Option<DateTime<Utc>> {
        [self.last_user_at, self.last_progress_at, self.enqueued_at]
            .into_iter()
            .flatten()
            .max()
    }
    /// One-line structured digest, ~120 tokens worst case per task.
    pub fn digest_line(&self, now: DateTime<Utc>) -> String {
        let kw = self.keywords.join(",");
        let mut line = format!(
            "[{}] {} {} | kw: {}",
            self.short_id, self.status, self.topic, kw
        );
        if !self.progress.trim().is_empty() {
            line.push_str(&format!(" | progress: {}", self.progress.trim()));
        } else if !self.digest.trim().is_empty() && self.digest.trim() != self.topic.trim() {
            line.push_str(&format!(" | {}", self.digest.trim()));
        }
        if let Some(at) = self.last_activity() {
            let mins = (now - at).num_minutes().max(0);
            line.push_str(&format!(" | last: {mins}m ago"));
        }
        line
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RouteKind {
    Short,
    Steer,
    NewTask,
    /// Follow up a finished task: admit a new job with `parent_task_id`.
    Continue,
    Status,
    AskUser,
}

impl RouteKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            RouteKind::Short => "short",
            RouteKind::Steer => "steer",
            RouteKind::NewTask => "new",
            RouteKind::Continue => "continue",
            RouteKind::Status => "status",
            RouteKind::AskUser => "ask",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SteerKind {
    Add,
    Correction,
    Question,
    Cancel,
}

impl SteerKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            SteerKind::Add => "steer",
            SteerKind::Correction => "correction",
            SteerKind::Question => "question",
            SteerKind::Cancel => "cancel",
        }
    }
}

#[derive(Debug, Clone)]
pub struct RouteDecision {
    pub kind: RouteKind,
    pub task_id: Option<String>,
    pub short_id: Option<String>,
    /// Candidate short ids for AskUser (best first).
    pub candidates: Vec<String>,
    pub steer_kind: SteerKind,
    /// 0 = deterministic Tier-0, 1 = lexical Tier-1.
    pub tier: u8,
    pub confidence: f64,
    /// (short_id, score) for every scored entry, best first. Audit material.
    pub scores: Vec<(String, f64)>,
    pub reason: String,
}

impl RouteDecision {
    fn new(kind: RouteKind, tier: u8, confidence: f64, reason: &str) -> Self {
        Self {
            kind,
            task_id: None,
            short_id: None,
            candidates: Vec::new(),
            steer_kind: SteerKind::Add,
            tier,
            confidence,
            scores: Vec::new(),
            reason: reason.to_string(),
        }
    }
    fn for_entry(mut self, entry: &RegistryEntry) -> Self {
        self.task_id = Some(entry.id.clone());
        self.short_id = Some(entry.short_id.clone());
        self
    }
}

#[derive(Debug, Clone, Default)]
pub struct RouteInput {
    pub text: String,
    /// Reply-quote already bound to this background task id (Tier-0).
    pub quoted_task_id: Option<String>,
    /// Host tables already judged this utterance Short / Long.
    pub host_short: bool,
    pub host_long: bool,
    pub lane_busy: bool,
}

// ---------------------------------------------------------------------------
// Deterministic topic / digest / keywords (Phase 0, no LLM)
// ---------------------------------------------------------------------------

pub fn topic_from_text(text: &str) -> String {
    let line = text
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("")
        .trim();
    let topic: String = line.chars().take(48).collect();
    if topic.is_empty() {
        "background task".to_string()
    } else {
        topic
    }
}

pub fn digest_from(topic: &str, status: &str, progress: &str) -> String {
    let mut digest = topic.trim().to_string();
    let progress = progress.trim();
    if !progress.is_empty() {
        digest.push_str(&format!(" — {progress}"));
    } else if !status.is_empty() {
        digest.push_str(&format!(" ({status})"));
    }
    digest.chars().take(200).collect()
}

const KEYWORD_STOP: &[&str] = &[
    "幫我", "唔該", "請", "the", "and", "for", "with", "this", "that", "please", "help",
];

/// Deterministic keyword extraction: dotted/numbered identifiers first
/// (`cs.CL`, `#467`, paths), then lexical tokens. Capped, de-duplicated.
pub fn keywords_from_text(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();
    let mut push = |kw: String, out: &mut Vec<String>| {
        let kw = kw
            .trim()
            .trim_matches(|c: char| ",，。、;；:：()（）".contains(c))
            .to_string();
        if kw.chars().count() >= 2 && seen.insert(kw.to_lowercase()) {
            out.push(kw);
        }
    };
    // Identifiers with internal punctuation the tokenizer would split.
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| ",，。、;；:：()（）\"'".contains(c));
        if token.contains('.') || token.contains('/') || token.starts_with('#') {
            push(token.trim_start_matches('#').to_string(), &mut out);
        }
    }
    // Whole ASCII words first: the tokenizer splits camelCase (`arXiv`
    // -> `ar`/`xiv`), but users type the whole name (`arxiv`).
    for raw in text.split_whitespace() {
        let token = raw.trim_matches(|c: char| ",，。、;；:：()（）\"'".contains(c));
        if token.len() >= 3 && token.chars().all(|c| c.is_ascii_alphanumeric()) {
            push(token.to_lowercase(), &mut out);
        }
    }
    for token in crate::tool_router::tokenize(text) {
        if KEYWORD_STOP.contains(&token.as_str()) {
            continue;
        }
        push(token, &mut out);
        if out.len() >= 12 {
            break;
        }
    }
    out.truncate(12);
    out
}

pub fn keywords_json(keywords: &[String]) -> String {
    serde_json::to_string(keywords).unwrap_or_else(|_| "[]".to_string())
}

pub fn parse_keywords(raw: &str) -> Vec<String> {
    serde_json::from_str::<Vec<String>>(raw).unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Ack / status templates — always name the destination
// ---------------------------------------------------------------------------

fn entry_label(entry: &RegistryEntry) -> String {
    format!("{}「{}」", entry.short_id, entry.topic)
}

pub fn ack_text(decision: &RouteDecision, registry: &[RegistryEntry], text: &str) -> String {
    let find = |short: &Option<String>| {
        short
            .as_ref()
            .and_then(|s| registry.iter().find(|e| &e.short_id == s))
    };
    let excerpt: String = text.trim().chars().take(60).collect();
    match decision.kind {
        RouteKind::Steer => match find(&decision.short_id) {
            Some(entry) if decision.steer_kind == SteerKind::Cancel => {
                format!("收到，停緊 {}。", entry_label(entry))
            }
            Some(entry) => format!("收到，入咗 {}：{excerpt}", entry_label(entry)),
            None => "收到，入咗嗰個 task。".to_string(),
        },
        RouteKind::Continue => match find(&decision.short_id) {
            Some(entry) => format!("收到，開咗新 task 跟進 {}：{excerpt}", entry_label(entry)),
            None => format!("收到，開咗新 task 跟進：{excerpt}"),
        },
        RouteKind::NewTask => format!("收到，開咗新 task 背景做緊：{excerpt}"),
        RouteKind::Status => status_text(decision, registry),
        RouteKind::AskUser => {
            let options: Vec<String> = decision
                .candidates
                .iter()
                .filter_map(|s| registry.iter().find(|e| &e.short_id == s))
                .map(entry_label)
                .collect();
            if options.is_empty() {
                "呢句係跟邊個 task？打 /tasks 睇下，再覆我 T 編號。".to_string()
            } else {
                format!(
                    "呢句係跟 {} 定開新 task？覆我 T 編號（例如 {}），或者覆「新」。",
                    options.join("、"),
                    decision.candidates.first().cloned().unwrap_or_default()
                )
            }
        }
        RouteKind::Short => String::new(),
    }
}

pub fn status_text(decision: &RouteDecision, registry: &[RegistryEntry]) -> String {
    if let Some(short) = &decision.short_id {
        if let Some(entry) = registry.iter().find(|e| &e.short_id == short) {
            let detail = if !entry.progress.trim().is_empty() {
                entry.progress.trim().to_string()
            } else if !entry.digest.trim().is_empty() {
                entry.digest.trim().to_string()
            } else {
                entry.status.clone()
            };
            return format!("{} 而家 {}：{}", entry_label(entry), entry.status, detail);
        }
    }
    tasks_list_text(registry)
}

pub fn tasks_list_text(registry: &[RegistryEntry]) -> String {
    if registry.is_empty() {
        return "而家冇 background task。".to_string();
    }
    let mut out = String::from("Tasks（覆 T 編號可以 steer / 問進度）：\n");
    for entry in registry {
        let detail = if !entry.progress.trim().is_empty() {
            entry.progress.trim()
        } else {
            entry.digest.trim()
        };
        out.push_str(&format!(
            "- {} [{}] {} — {}\n",
            entry.short_id, entry.status, entry.topic, detail
        ));
    }
    out.trim_end().to_string()
}

// ---------------------------------------------------------------------------
// Router
// ---------------------------------------------------------------------------

fn contains_any(text: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| text.contains(n))
}

fn is_status_question(text: &str) -> bool {
    let lower = text.to_lowercase();
    contains_any(
        text,
        &[
            "搞掂未",
            "做完未",
            "完成未",
            "做成點",
            "做到邊",
            "去到邊",
            "而家做緊咩",
            "做緊咩",
            "幾時開始",
            "幾時搞掂",
            "點呀",
            "進度",
        ],
    ) || lower.contains("what are you doing")
        || lower.contains("status")
}

fn is_cancel_text(text: &str) -> bool {
    let lower = text.to_lowercase();
    contains_any(
        text,
        &["停咗", "停左", "取消", "唔使做喇", "唔好再做", "停低"],
    ) || lower.starts_with("cancel")
        || lower.contains(" stop ")
        || lower.trim() == "stop"
}

fn is_correction_text(text: &str) -> bool {
    contains_any(
        text,
        &[
            "唔好用",
            "唔好改",
            "改返",
            "改做",
            "換返",
            "唔係",
            "唔啱",
            "錯咗",
        ],
    )
}

fn steer_kind_of(text: &str) -> SteerKind {
    if is_cancel_text(text) {
        SteerKind::Cancel
    } else if is_correction_text(text) {
        SteerKind::Correction
    } else {
        SteerKind::Add
    }
}

fn is_short_phrase(text: &str) -> bool {
    let trimmed = text
        .trim()
        .trim_end_matches(['.', '!', '?', '。', '！', '？', '呀', '啦'])
        .trim();
    let lower = trimmed.to_lowercase();
    matches!(
        lower.as_str(),
        "ok" | "okay"
            | "yes"
            | "no"
            | "y"
            | "n"
            | "thanks"
            | "thank you"
            | "sure"
            | "好"
            | "唔該"
            | "明白"
            | "收到"
            | "得"
            | "係"
            | "唔係"
            | "好呀"
            | "明白唔該"
            | "新"
    ) || (trimmed.chars().count() <= 8
        && contains_any(trimmed, &["唔該", "明白", "收到", "thanks"]))
        || contains_any(text, &["今日幾度", "而家幾點", "今日天氣"])
}

/// Explicit `T<n>` mentions, in order. ASCII T only, word-ish boundary.
pub fn explicit_short_ids(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < chars.len() {
        if (chars[i] == 'T' || chars[i] == 't') && (i == 0 || !chars[i - 1].is_ascii_alphanumeric())
        {
            let mut j = i + 1;
            let mut digits = String::new();
            while j < chars.len() && chars[j].is_ascii_digit() {
                digits.push(chars[j]);
                j += 1;
            }
            if !digits.is_empty() && (j >= chars.len() || !chars[j].is_ascii_alphanumeric()) {
                out.push(format!("T{}", digits.trim_start_matches('0')));
                i = j;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn new_task_signal(text: &str) -> bool {
    contains_any(
        text,
        &[
            "另外",
            "開個新",
            "新 task",
            "幫我睇",
            "幫我查",
            "幫我研究",
            "幫我寫",
            "幫我整",
            "幫我做",
            "研究下",
            "睇下部",
            "睇下點解",
            "點解咁慢",
            "點解慢",
            "睇下 NAS",
            "寫封",
            "背景做",
        ],
    )
}

fn continuation_signal(text: &str) -> bool {
    contains_any(
        text,
        &[
            "加埋",
            "加多",
            "跟住",
            "繼續",
            "之前嗰個",
            "嗰個",
            "嗰邊",
            "再清",
            "再加",
            "都加",
            "埋去",
        ],
    )
}

fn follow_up_signal(text: &str) -> bool {
    contains_any(text, &["再", "跟進", "繼續", "埋", "加埋"])
}

/// BM25-style lexical score of `text` against every registry entry.
/// Topic/keyword tokens weigh most; exact keyword substring (e.g. `arxiv`,
/// `cs.cl`) boosts; recent activity decays less.
pub fn score_registry(
    text: &str,
    registry: &[RegistryEntry],
    now: DateTime<Utc>,
) -> Vec<(String, f64)> {
    let query_terms = crate::tool_router::tokenize(text);
    let lower = text.to_lowercase();
    let docs: Vec<HashMap<String, f64>> = registry
        .iter()
        .map(|entry| {
            let mut weights: HashMap<String, f64> = HashMap::new();
            let add = |s: &str, w: f64, weights: &mut HashMap<String, f64>| {
                for term in crate::tool_router::tokenize(s) {
                    *weights.entry(term).or_insert(0.0) += w;
                }
            };
            add(&entry.topic, 3.0, &mut weights);
            for kw in &entry.keywords {
                add(kw, 4.0, &mut weights);
            }
            add(&entry.digest, 1.0, &mut weights);
            add(&entry.progress, 1.0, &mut weights);
            weights
        })
        .collect();
    let n = registry.len().max(1) as f64;
    let mut df: HashMap<&str, usize> = HashMap::new();
    for doc in &docs {
        for term in doc.keys() {
            *df.entry(term.as_str()).or_insert(0) += 1;
        }
    }
    let mut scored: Vec<(String, f64)> = registry
        .iter()
        .zip(docs.iter())
        .map(|(entry, doc)| {
            let mut score = 0.0;
            let mut seen_terms: HashSet<&str> = HashSet::new();
            for term in &query_terms {
                if !seen_terms.insert(term.as_str()) {
                    continue;
                }
                if let Some(&weight) = doc.get(term) {
                    let docs_with = *df.get(term.as_str()).unwrap_or(&0) as f64;
                    let idf = ((n - docs_with + 0.5) / (docs_with + 0.5) + 1.0)
                        .ln()
                        .max(0.05);
                    score += idf * (weight / (weight + 1.5));
                }
            }
            // Exact keyword / topic substring: `arxiv`, `cs.cl`, `scheduler`.
            for kw in &entry.keywords {
                let kw_lower = kw.to_lowercase();
                if kw_lower.chars().count() >= 3 && lower.contains(&kw_lower) {
                    score += 1.2;
                }
            }
            // Time decay: a/b/a returns usually name the topic (lexical wins);
            // pure continuation follows the most recent activity.
            if let Some(at) = entry.last_activity() {
                let age_mins = (now - at).num_minutes().max(0) as f64;
                let factor = if age_mins <= 10.0 {
                    1.15
                } else if age_mins <= 60.0 {
                    1.05
                } else if age_mins <= 360.0 {
                    0.9
                } else if age_mins <= 1440.0 {
                    0.75
                } else {
                    0.6
                };
                score *= factor;
            }
            (entry.short_id.clone(), score)
        })
        .collect();
    scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
    scored
}

fn entry_by_short<'a>(registry: &'a [RegistryEntry], short: &str) -> Option<&'a RegistryEntry> {
    registry.iter().find(|e| e.short_id == short)
}

fn steer_or_continue(entry: &RegistryEntry, text: &str, tier: u8, reason: &str) -> RouteDecision {
    let kind = if entry.is_done() {
        RouteKind::Continue
    } else {
        RouteKind::Steer
    };
    let mut decision = RouteDecision::new(kind, tier, 0.95, reason).for_entry(entry);
    decision.steer_kind = steer_kind_of(text);
    if entry.is_done() && decision.steer_kind == SteerKind::Cancel {
        decision.steer_kind = SteerKind::Add;
    }
    decision
}

pub fn route(input: &RouteInput, registry: &[RegistryEntry], now: DateTime<Utc>) -> RouteDecision {
    let text = input.text.trim();
    let scores = score_registry(text, registry, now);
    let with_scores = |mut d: RouteDecision| {
        d.scores = scores.clone();
        d
    };

    // Tier-0: commands.
    if text.starts_with('/') {
        let cmd = text
            .trim_start_matches('/')
            .split(|c: char| c.is_whitespace() || c == '@')
            .next()
            .unwrap_or("");
        if cmd == "tasks" {
            return with_scores(RouteDecision::new(
                RouteKind::Status,
                0,
                1.0,
                "command /tasks",
            ));
        }
        return with_scores(RouteDecision::new(RouteKind::Short, 0, 1.0, "command"));
    }

    // Tier-0: explicit T<n>. "唔係 T1，係 T2" targets the last mention.
    let explicit = explicit_short_ids(text);
    if let Some(target) = explicit.last() {
        if let Some(entry) = entry_by_short(registry, target) {
            if is_status_question(text) && !is_cancel_text(text) {
                return with_scores(
                    RouteDecision::new(RouteKind::Status, 0, 0.98, "explicit T status")
                        .for_entry(entry),
                );
            }
            return with_scores(steer_or_continue(entry, text, 0, "explicit T"));
        }
        let mut decision = RouteDecision::new(RouteKind::AskUser, 0, 0.4, "unknown T id");
        decision.candidates = registry
            .iter()
            .filter(|e| e.is_active())
            .take(3)
            .map(|e| e.short_id.clone())
            .collect();
        return with_scores(decision);
    }

    // Tier-0: reply-quote binding (existing behaviour, highest confidence).
    if let Some(quoted) = &input.quoted_task_id {
        if let Some(entry) = registry.iter().find(|e| &e.id == quoted) {
            if entry.is_active() {
                return with_scores(steer_or_continue(entry, text, 0, "reply quote"));
            }
            return with_scores(steer_or_continue(entry, text, 0, "reply quote done"));
        }
    }

    let active: Vec<&RegistryEntry> = registry.iter().filter(|e| e.is_active()).collect();
    let top = scores.first().cloned();
    let second = scores.get(1).cloned();
    let top_entry = top
        .as_ref()
        .and_then(|(short, _)| entry_by_short(registry, short));
    let top_score = top.as_ref().map(|(_, s)| *s).unwrap_or(0.0);
    let second_score = second.as_ref().map(|(_, s)| *s).unwrap_or(0.0);
    let margin = top_score - second_score;

    // Tier-0: status questions never steer. A strong lexical match names the
    // task; otherwise list the registry (safe, no mis-steer).
    if is_status_question(text) {
        if let Some(entry) = top_entry {
            if top_score >= 0.8 && margin >= 0.3 {
                return with_scores(
                    RouteDecision::new(RouteKind::Status, 0, 0.9, "status + topic match")
                        .for_entry(entry),
                );
            }
        }
        if active.len() == 1 {
            return with_scores(
                RouteDecision::new(RouteKind::Status, 0, 0.9, "status, one active")
                    .for_entry(active[0]),
            );
        }
        return with_scores(RouteDecision::new(
            RouteKind::Status,
            0,
            0.85,
            "status list",
        ));
    }

    // Tier-0: exact short phrases / host-table Short with no task reference.
    if is_short_phrase(text)
        || (input.host_short && !continuation_signal(text) && !is_correction_text(text))
    {
        return with_scores(RouteDecision::new(
            RouteKind::Short,
            0,
            0.95,
            "short phrase",
        ));
    }

    // Destructive steer needs a named/strong target, else ask.
    if is_cancel_text(text) {
        if let Some(entry) = top_entry {
            if entry.is_active() && top_score >= 1.0 && margin >= 0.4 {
                return with_scores(steer_or_continue(entry, text, 1, "cancel + topic match"));
            }
        }
        if active.len() == 1 {
            return with_scores(steer_or_continue(active[0], text, 1, "cancel, one active"));
        }
        let mut decision = RouteDecision::new(RouteKind::AskUser, 1, 0.4, "cancel ambiguous");
        decision.steer_kind = SteerKind::Cancel;
        decision.candidates = active.iter().take(3).map(|e| e.short_id.clone()).collect();
        return with_scores(decision);
    }

    // Multi-intent in one sentence is Phase 2; ask rather than half-apply.
    if text.contains("同埋") && new_task_signal(text) && top_score >= 0.8 {
        let mut decision = RouteDecision::new(RouteKind::AskUser, 1, 0.45, "multi-intent");
        if let Some((short, _)) = &top {
            decision.candidates = vec![short.clone()];
        }
        return with_scores(decision);
    }

    // Tier-1: strong lexical match steers (or continues a done task when the
    // wording is a follow-up). Margin guards a/b confusion.
    if let Some(entry) = top_entry {
        let steerable = entry.is_active() || (entry.is_done() && follow_up_signal(text));
        if steerable && top_score >= 1.1 && margin >= 0.35 {
            let mut decision = steer_or_continue(entry, text, 1, "lexical match");
            decision.confidence = (0.65 + top_score * 0.1).min(0.95);
            return with_scores(decision);
        }
        // Middle zone: some overlap but not decisive.
        if entry.is_active() && top_score >= 0.55 && margin < 0.35 && !new_task_signal(text) {
            let mut decision = RouteDecision::new(RouteKind::AskUser, 1, 0.45, "lexical tie");
            decision.candidates = scores
                .iter()
                .filter(|(_, s)| *s >= 0.4)
                .take(3)
                .map(|(short, _)| short.clone())
                .collect();
            return with_scores(decision);
        }
    }

    // Explicit new-work wording with no decisive task match opens a task.
    if new_task_signal(text) || input.host_long {
        return with_scores(RouteDecision::new(
            RouteKind::NewTask,
            1,
            0.85,
            "new work signal",
        ));
    }

    // Continuation wording: follow the most recent active task when it is
    // clearly the recent one; otherwise ask.
    if continuation_signal(text) || is_correction_text(text) {
        if active.len() == 1 {
            return with_scores(steer_or_continue(
                active[0],
                text,
                1,
                "continuation, one active",
            ));
        }
        let mut by_recent = active.clone();
        by_recent.sort_by_key(|e| std::cmp::Reverse(e.last_activity()));
        if let Some(recent) = by_recent.first() {
            let recent_age = recent
                .last_activity()
                .map(|at| (now - at).num_minutes())
                .unwrap_or(i64::MAX);
            let second_age = by_recent
                .get(1)
                .and_then(|e| e.last_activity())
                .map(|at| (now - at).num_minutes())
                .unwrap_or(i64::MAX);
            // A bare "加埋" right after touching one task follows it; a
            // pronoun naming "之前嗰個" with several candidates asks.
            if recent_age <= 5
                && second_age >= recent_age + 10
                && !text.contains("之前嗰個")
                && !is_correction_text(text)
            {
                return with_scores(steer_or_continue(recent, text, 1, "continuation, recent"));
            }
        }
        if !active.is_empty() {
            let mut decision =
                RouteDecision::new(RouteKind::AskUser, 1, 0.45, "continuation ambiguous");
            decision.candidates = by_recent
                .iter()
                .take(3)
                .map(|e| e.short_id.clone())
                .collect();
            return with_scores(decision);
        }
    }

    // Longer work-like requests with no task match are new tasks; questions
    // and chat stay on the interactive lane. While the lane is busy and
    // tasks are active, an unclassifiable instruction asks instead of
    // blindly steering the running turn.
    let work_verb = contains_any(
        text,
        &[
            "幫我", "研究", "寫", "整", "查", "睇下", "檢查", "分析", "整理",
        ],
    );
    if work_verb && text.chars().count() >= 8 {
        return with_scores(RouteDecision::new(
            RouteKind::NewTask,
            1,
            0.7,
            "work request",
        ));
    }
    if input.lane_busy && active.len() > 1 && text.chars().count() >= 6 && top_score >= 0.4 {
        let mut decision = RouteDecision::new(RouteKind::AskUser, 1, 0.4, "busy, unclear target");
        decision.candidates = active.iter().take(3).map(|e| e.short_id.clone()).collect();
        return with_scores(decision);
    }
    with_scores(RouteDecision::new(
        RouteKind::Short,
        1,
        0.6,
        "fallback short",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 12, 21, 16, 0, 0).unwrap()
    }

    fn entry(
        short: &str,
        topic: &str,
        keywords: &[&str],
        status: &str,
        digest: &str,
        mins_ago: i64,
    ) -> RegistryEntry {
        RegistryEntry {
            short_id: short.to_string(),
            id: format!("id-{short}"),
            topic: topic.to_string(),
            digest: digest.to_string(),
            keywords: keywords.iter().map(|s| s.to_string()).collect(),
            status: status.to_string(),
            progress: String::new(),
            last_user_at: Some(now() - chrono::Duration::minutes(mins_ago)),
            last_progress_at: None,
            enqueued_at: Some(now() - chrono::Duration::minutes(mins_ago + 5)),
            finished_at: None,
            parent_task_id: None,
        }
    }

    /// a/b/a registry: T1 arXiv running, T2 scheduler queued, T3 Drive done.
    fn registry() -> Vec<RegistryEntry> {
        vec![
            entry(
                "T1",
                "arXiv 每日摘要",
                &["arxiv", "cs.ai", "pipeline", "摘要"],
                "running",
                "做緊 arXiv cs.AI 摘要 pipeline，3/5 batch",
                2,
            ),
            entry(
                "T2",
                "RustFox #467 scheduler cap",
                &["467", "scheduler", "auto-resume", "cap"],
                "queued",
                "排隊等 scheduler auto-resume cap 改動",
                18,
            ),
            entry(
                "T3",
                "Drive dedupe 清理",
                &["drive", "duplicate", "dedupe", "大檔"],
                "done",
                "已完成 Drive duplicate 清理",
                50,
            ),
        ]
    }

    struct Case {
        text: &'static str,
        kind: RouteKind,
        short: Option<&'static str>,
    }

    fn eval_cases() -> Vec<Case> {
        use RouteKind::*;
        let c = |text, kind, short| Case { text, kind, short };
        vec![
            c("加埋 cs.CL", Steer, Some("T1")),
            c("arXiv 嗰個加埋 cs.CL", Steer, Some("T1")),
            c("T1 加埋 cs.CL", Steer, Some("T1")),
            c("467 嗰個 cap 改做 2 次", Steer, Some("T2")),
            c("scheduler 嗰個唔好改 auto-resume 上限住", Steer, Some("T2")),
            c("T2 停咗佢", Steer, Some("T2")),
            c("停咗 scheduler 嗰個", Steer, Some("T2")),
            c("另外睇下 NAS 點解咁慢", NewTask, None),
            c("幫我研究下香港天氣預報點 visualize", NewTask, None),
            c("arXiv 嗰邊搞掂未", Status, Some("T1")),
            c("做成點呀", Status, None),
            c("/tasks", Status, None),
            c("好", Short, None),
            c("thanks", Short, None),
            c("今日幾度", Short, None),
            c("Drive 嗰啲再清埋大檔", Continue, Some("T3")),
            c("唔好用 qwen，用返 Glimmer", AskUser, None),
            c("改返之前嗰個", AskUser, None),
            c("加埋 cs.CL，同埋睇下 NAS 點解慢", AskUser, None),
            c("T2 嗰個幾時開始", Status, Some("T2")),
            c("arxiv pipeline 而家去到邊", Status, Some("T1")),
            c("幫我寫封 email 俾 Stella 問公司 plan", NewTask, None),
            c("scheduler cap 嗰度加埋 test", Steer, Some("T2")),
            c("摘要嗰個唔好太長，短啲", Steer, Some("T1")),
            c("唔係 T1，係 T2，cap 改 2 次", Steer, Some("T2")),
            c("明白，唔該", Short, None),
            c("NAS 嗰個點呀", Status, None),
            c("繼續 arXiv 嗰個，加多 cs.LG", Steer, Some("T1")),
            c("Drive dedupe 做完未", Status, Some("T3")),
            c("幫我睇下部 NAS 硬碟健康", NewTask, None),
            c("cap 嗰個改返做 3 次", Steer, Some("T2")),
            c("之前嗰個加埋", AskUser, None),
            c("ok", Short, None),
            c("停咗佢", AskUser, None),
            c("T3 再清埋大檔", Continue, Some("T3")),
            c("研究下 JEPA 最新 paper 寫 brief", NewTask, None),
            c("arXiv 摘要唔好用 qwen", Steer, Some("T1")),
            c("而家做緊咩", Status, None),
            c("加埋", Steer, Some("T1")),
            c("另外開個新 task 睇 NAS", NewTask, None),
        ]
    }

    #[test]
    fn cantonese_aba_eval_set_meets_targets() {
        let registry = registry();
        let cases = eval_cases();
        assert!(cases.len() >= 30, "eval set must have 30+ cases");
        let mut correct = 0usize;
        let mut mis_steer = 0usize;
        let mut asks = 0usize;
        let mut failures = Vec::new();
        for case in &cases {
            let decision = route(
                &RouteInput {
                    text: case.text.to_string(),
                    lane_busy: true,
                    ..Default::default()
                },
                &registry,
                now(),
            );
            if decision.kind == RouteKind::AskUser {
                asks += 1;
            }
            let kind_ok = decision.kind == case.kind;
            let short_ok = match case.short {
                Some(expected) => decision.short_id.as_deref() == Some(expected),
                None => true,
            };
            if kind_ok && short_ok {
                correct += 1;
            } else {
                failures.push(format!(
                    "{:?} expected {:?}/{:?} got {:?}/{:?} ({}) scores={:?}",
                    case.text,
                    case.kind,
                    case.short,
                    decision.kind,
                    decision.short_id,
                    decision.reason,
                    decision.scores
                ));
            }
            // Mis-steer: steering/continuing a task that is not the labelled
            // target (including steering when the label is not a steer).
            if matches!(decision.kind, RouteKind::Steer | RouteKind::Continue)
                && decision.short_id.as_deref() != case.short
            {
                mis_steer += 1;
            }
        }
        let total = cases.len() as f64;
        let accuracy = correct as f64 / total;
        let mis_steer_rate = mis_steer as f64 / total;
        let ask_rate = asks as f64 / total;
        println!(
            "fast-ack eval: n={} accuracy={:.1}% mis-steer={:.1}% ask={:.1}%",
            cases.len(),
            accuracy * 100.0,
            mis_steer_rate * 100.0,
            ask_rate * 100.0
        );
        assert!(
            failures.is_empty(),
            "eval failures:\n{}",
            failures.join("\n")
        );
        assert!(mis_steer_rate < 0.02, "mis-steer {mis_steer_rate:.3} >= 2%");
        assert!(accuracy >= 0.9, "accuracy {accuracy:.3} < 90%");
    }

    #[test]
    fn quote_and_unknown_t_and_cancel_kind() {
        let registry = registry();
        let quoted = route(
            &RouteInput {
                text: "窄啲範圍".into(),
                quoted_task_id: Some("id-T2".into()),
                ..Default::default()
            },
            &registry,
            now(),
        );
        assert_eq!(quoted.kind, RouteKind::Steer);
        assert_eq!(quoted.short_id.as_deref(), Some("T2"));
        assert_eq!(quoted.tier, 0);

        let unknown = route(
            &RouteInput {
                text: "T9 加埋".into(),
                ..Default::default()
            },
            &registry,
            now(),
        );
        assert_eq!(unknown.kind, RouteKind::AskUser);

        let cancel = route(
            &RouteInput {
                text: "T1 停咗佢".into(),
                ..Default::default()
            },
            &registry,
            now(),
        );
        assert_eq!(cancel.steer_kind, SteerKind::Cancel);
    }

    #[test]
    fn ack_names_destination_and_ask_lists_candidates() {
        let registry = registry();
        let steer = route(
            &RouteInput {
                text: "加埋 cs.CL".into(),
                ..Default::default()
            },
            &registry,
            now(),
        );
        let ack = ack_text(&steer, &registry, "加埋 cs.CL");
        assert!(ack.contains("T1"), "{ack}");
        assert!(ack.contains("arXiv"), "{ack}");

        let ask = route(
            &RouteInput {
                text: "改返之前嗰個".into(),
                ..Default::default()
            },
            &registry,
            now(),
        );
        let ack = ack_text(&ask, &registry, "改返之前嗰個");
        assert!(ack.contains("T1") && ack.contains("T2"), "{ack}");

        let list = tasks_list_text(&registry);
        assert!(list.contains("T1") && list.contains("T3"), "{list}");
    }

    #[test]
    fn keywords_and_topic_are_deterministic() {
        let kw = keywords_from_text("幫我睇 arXiv cs.CL 同 #467 scheduler cap");
        assert!(kw.iter().any(|k| k == "cs.CL"), "{kw:?}");
        assert!(kw.iter().any(|k| k == "467"), "{kw:?}");
        assert_eq!(topic_from_text("第一行主題\n第二行"), "第一行主題");
        assert!(digest_from("主題", "running", "3/5").contains("3/5"));
    }
}
