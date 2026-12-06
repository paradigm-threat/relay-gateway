//! Twofold SI console state: log-delta outbox, annotation overlay, jobs, Cache A (topic curation).
//!
//! Remote MCP cannot see local IRC. We ship sanitized deltas, cache **assignment / OS plans**
//! (never chat logs as HIT payloads), and annotate via a local overlay (no PRIVMSG rewrite).

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Reserved topic for uncognized / non-OS backlog (track everything; cache OS only).
pub const UNORGANIZED_TOPIC_ID: u32 = 6;
pub const UNORGANIZED_SLUG: &str = "unorganized";

static CONSOLE: OnceLock<Mutex<SiConsoleState>> = OnceLock::new();

pub fn state_path() -> PathBuf {
    if let Ok(p) = std::env::var("RELAY_SI_CONSOLE_STATE_PATH") {
        let t = p.trim();
        if !t.is_empty() {
            return PathBuf::from(t);
        }
    }
    let base = crate::inference_cache::persist_path();
    base.with_file_name("si-console-state.json")
}

pub fn store() -> std::sync::MutexGuard<'static, SiConsoleState> {
    CONSOLE
        .get_or_init(|| Mutex::new(SiConsoleState::load_or_default(state_path())))
        .lock()
        .unwrap_or_else(|e| e.into_inner())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JobStatus {
    Pending,
    Planning,
    AwaitingApproval,
    Running,
    Ready,
    Done,
    Failed,
    Cancelled,
    Unresolved,
}

impl JobStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            JobStatus::Pending => "pending",
            JobStatus::Planning => "planning",
            JobStatus::AwaitingApproval => "awaiting_approval",
            JobStatus::Running => "running",
            JobStatus::Ready => "ready",
            JobStatus::Done => "done",
            JobStatus::Failed => "failed",
            JobStatus::Cancelled => "cancelled",
            JobStatus::Unresolved => "unresolved",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LogLine {
    pub msg_ref: String,
    pub text: String,
    #[serde(default)]
    pub nick: String,
    #[serde(default)]
    pub ts: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Assignment {
    pub msg_ref: String,
    pub topic_id: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub topic_title: Option<String>,
    #[serde(default)]
    pub create_topic: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurationPlan {
    pub assignments: Vec<Assignment>,
    #[serde(default)]
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_key: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SiJob {
    pub job_id: String,
    pub topic_id: u32,
    pub status: JobStatus,
    #[serde(default)]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub template_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<Value>,
    #[serde(default)]
    pub confirm_required: bool,
    #[serde(default)]
    pub msg_refs: Vec<String>,
    #[serde(default)]
    pub updated_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TopicReassignPlan {
    pub from_topic_id: u32,
    pub to_topic_id: u32,
    #[serde(default)]
    pub msg_refs: Vec<String>,
    #[serde(default)]
    pub reason: String,
    #[serde(default)]
    pub create_topic: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_topic_slug: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub to_topic_title: Option<String>,
}

/// File-history curation policy (Phase 16 C2). Default cadence = daily.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CurationRules {
    /// `daily` | `idle` | `daily_plus_idle` | `manual`
    #[serde(default = "default_cadence")]
    pub cadence: String,
    /// Idle debounce seconds when idle modes are enabled (legacy default 120).
    #[serde(default = "default_idle_secs")]
    pub idle_debounce_sec: u64,
    /// Wall-clock hour (0–23) for daily catch-up when cadence includes daily.
    #[serde(default = "default_daily_hour")]
    pub daily_hour_local: u8,
    #[serde(default = "default_path_allow")]
    pub path_allow: Vec<String>,
    #[serde(default = "default_path_deny")]
    pub path_deny: Vec<String>,
    #[serde(default = "default_true")]
    pub topic_batch: bool,
    #[serde(default)]
    pub quiet_hours: Option<String>,
    /// Prefer meaningful commit subjects (reasoning) over bare file lists.
    #[serde(default = "default_true")]
    pub reasoned_messages: bool,
    #[serde(default = "default_true")]
    pub use_branches_for_topics: bool,
    #[serde(default)]
    pub enabled: bool,
}

fn default_cadence() -> String {
    "daily".into()
}
fn default_idle_secs() -> u64 {
    120
}
fn default_daily_hour() -> u8 {
    2
}
fn default_true() -> bool {
    true
}
fn default_path_allow() -> Vec<String> {
    // Dual-root: shell overlay + Desktop (skip non-git Desktop at cycle time).
    vec!["~/.clevos/shell/**".into(), "~/Desktop/**".into()]
}
fn default_path_deny() -> Vec<String> {
    vec![
        "**/.env*".into(),
        "**/node_modules/**".into(),
        "**/target/**".into(),
        "**/*.key".into(),
    ]
}

impl Default for CurationRules {
    fn default() -> Self {
        Self {
            cadence: default_cadence(),
            idle_debounce_sec: default_idle_secs(),
            daily_hour_local: default_daily_hour(),
            path_allow: default_path_allow(),
            path_deny: default_path_deny(),
            topic_batch: true,
            quiet_hours: None,
            reasoned_messages: true,
            use_branches_for_topics: true,
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
struct PersistConsole {
    #[serde(default)]
    outbox: Vec<LogLine>,
    #[serde(default)]
    acked_through: String,
    #[serde(default)]
    overlay: HashMap<String, u32>,
    #[serde(default)]
    topics: HashMap<String, TopicMeta>,
    #[serde(default)]
    jobs: Vec<SiJob>,
    #[serde(default)]
    curation_cache: HashMap<String, CurationPlan>,
    #[serde(default)]
    next_dynamic_topic: u32,
    #[serde(default)]
    pending_reassign: Option<TopicReassignPlan>,
    #[serde(default)]
    curation_rules: CurationRules,
    #[serde(default)]
    last_curation_run_at: u64,
    #[serde(default)]
    curation_runs: u64,
    #[serde(default)]
    curation_commits: u64,
    #[serde(default)]
    curation_skips: u64,
    #[serde(default)]
    curation_binary_skips: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TopicMeta {
    id: u32,
    slug: String,
    title: String,
    #[serde(default)]
    kind: String,
    #[serde(default)]
    status: String,
}

pub struct SiConsoleState {
    path: PathBuf,
    data: PersistConsole,
}

impl SiConsoleState {
    fn load_or_default(path: PathBuf) -> Self {
        let data = read_console(&path).unwrap_or_else(|| PersistConsole {
            next_dynamic_topic: 100,
            topics: default_topics(),
            ..PersistConsole::default()
        });
        let mut st = Self { path, data };
        if st.data.topics.is_empty() {
            st.data.topics = default_topics();
        }
        if !st.data.topics.contains_key(&UNORGANIZED_TOPIC_ID.to_string()) {
            st.data.topics.insert(
                UNORGANIZED_TOPIC_ID.to_string(),
                TopicMeta {
                    id: UNORGANIZED_TOPIC_ID,
                    slug: UNORGANIZED_SLUG.into(),
                    title: "Unorganized".into(),
                    kind: "backlog".into(),
                    status: "idle".into(),
                },
            );
        }
        if st.data.next_dynamic_topic < 100 {
            st.data.next_dynamic_topic = 100;
        }
        st
    }

    fn persist(&self) {
        let _ = write_console(&self.path, &self.data);
    }

    /// Append raw lines to the outbox (pre-sanitize). Dedupes by msg_ref.
    pub fn outbox_append(&mut self, lines: &[LogLine]) -> Value {
        for line in lines {
            if line.msg_ref.trim().is_empty() {
                continue;
            }
            if self.data.outbox.iter().any(|e| e.msg_ref == line.msg_ref) {
                continue;
            }
            // Drop already-acked
            if !self.data.acked_through.is_empty() && line.msg_ref <= self.data.acked_through {
                continue;
            }
            self.data.outbox.push(LogLine {
                msg_ref: line.msg_ref.clone(),
                text: line.text.clone(),
                nick: line.nick.clone(),
                ts: if line.ts == 0 { now_secs() } else { line.ts },
            });
        }
        self.persist();
        json!({
            "queued": self.data.outbox.len(),
            "acked_through": self.data.acked_through,
        })
    }

    /// Sanitized delta since last ack (at-least-once until ack).
    pub fn outbox_delta(&self) -> Value {
        let lines: Vec<Value> = self
            .data
            .outbox
            .iter()
            .map(|l| {
                let sanitized = sanitize_line(&l.text);
                json!({
                    "msg_ref": l.msg_ref,
                    "text": sanitized.text,
                    "redacted": sanitized.redacted,
                    "nick": l.nick,
                    "ts": l.ts,
                })
            })
            .collect();
        json!({
            "acked_through": self.data.acked_through,
            "lines": lines,
            "count": lines.len(),
        })
    }

    pub fn outbox_ack(&mut self, through_msg_ref: &str) -> Value {
        if through_msg_ref.is_empty() {
            return json!({ "acked": false, "error": "through_msg_ref required" });
        }
        self.data.acked_through = through_msg_ref.to_string();
        self.data
            .outbox
            .retain(|l| l.msg_ref > self.data.acked_through);
        self.persist();
        json!({
            "acked": true,
            "acked_through": self.data.acked_through,
            "remaining": self.data.outbox.len(),
        })
    }

    /// Cache A: curate topics from a sanitized delta. Batch-assigns every msg_ref.
    pub fn curate_topics(&mut self, lines: &[Value], use_cache: bool) -> Value {
        let mut refs: Vec<(String, String)> = Vec::new();
        for line in lines {
            let msg_ref = line
                .get("msg_ref")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let text = line
                .get("text")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if msg_ref.is_empty() {
                continue;
            }
            refs.push((msg_ref, sanitize_line(&text).text));
        }
        if refs.is_empty() {
            // Fall back to current outbox delta
            for l in &self.data.outbox {
                refs.push((l.msg_ref.clone(), sanitize_line(&l.text).text));
            }
        }
        if refs.is_empty() {
            return json!({
                "status": "MISS",
                "assignments": [],
                "message": "no lines to curate",
            });
        }

        let cache_key = curation_cache_key(&refs);
        if use_cache {
            if let Some(plan) = self.data.curation_cache.get(&cache_key).cloned() {
                let applied = self.apply_curation_plan(&plan);
                return json!({
                    "status": "HIT",
                    "source": "cache_a",
                    "cache_key": cache_key,
                    "plan": plan,
                    "applied": applied,
                });
            }
        }

        let plan = self.build_curation_plan(&refs);
        self.data
            .curation_cache
            .insert(cache_key.clone(), plan.clone());
        let applied = self.apply_curation_plan(&plan);
        // Advance ack through last msg in batch
        if let Some((last, _)) = refs.last() {
            self.data.acked_through = last.clone();
            self.data
                .outbox
                .retain(|l| l.msg_ref > self.data.acked_through);
        }
        self.persist();
        json!({
            "status": "MISS",
            "source": "local_rules",
            "cache_key": cache_key,
            "plan": plan,
            "applied": applied,
            "acked_through": self.data.acked_through,
        })
    }

    fn build_curation_plan(&mut self, refs: &[(String, String)]) -> CurationPlan {
        // Group consecutive / same-batch lines that classify to the same OS family,
        // or share a non-OS bucket → Unorganized. Critical: every msg_ref gets an assignment.
        let mut assignments = Vec::new();
        let mut active_topic: Option<(u32, String, String, bool)> = None;

        for (msg_ref, text) in refs {
            let classified = crate::inference_cache::classify_ask(text);
            let template_id = classified.as_ref().map(|(t, _, _)| t.as_str());
            let (topic_id, slug, title, create, kind) =
                if let Some(family) = family_for_curation(text, template_id) {
                    if let Some((tid, s, t, _)) = &active_topic {
                        if s == &family.slug {
                            (*tid, s.clone(), t.clone(), false, "os".to_string())
                        } else {
                            let tid = self.alloc_topic(&family.slug, &family.title, "os");
                            active_topic =
                                Some((tid, family.slug.clone(), family.title.clone(), true));
                            (tid, family.slug, family.title, true, "os".to_string())
                        }
                    } else {
                        // Prefer static family topic if present
                        let tid = static_family_topic_id(&family.slug)
                            .unwrap_or_else(|| self.alloc_topic(&family.slug, &family.title, "os"));
                        let create = static_family_topic_id(&family.slug).is_none();
                        active_topic =
                            Some((tid, family.slug.clone(), family.title.clone(), create));
                        (tid, family.slug, family.title, create, "os".to_string())
                    }
                } else {
                    active_topic = None;
                    (
                        UNORGANIZED_TOPIC_ID,
                        UNORGANIZED_SLUG.to_string(),
                        "Unorganized".to_string(),
                        false,
                        "backlog".to_string(),
                    )
                };

            let _ = kind;
            let already = assignments.iter().any(|a: &Assignment| a.topic_id == topic_id);
            assignments.push(Assignment {
                msg_ref: msg_ref.clone(),
                topic_id,
                topic_slug: Some(slug),
                topic_title: Some(title),
                create_topic: create && !already,
            });
        }

        CurationPlan {
            assignments,
            source: "local_rules".into(),
            cache_key: Some(curation_cache_key(refs)),
        }
    }

    fn alloc_topic(&mut self, slug: &str, title: &str, kind: &str) -> u32 {
        for t in self.data.topics.values() {
            if t.slug == slug {
                return t.id;
            }
        }
        let id = self.data.next_dynamic_topic;
        self.data.next_dynamic_topic += 1;
        self.data.topics.insert(
            id.to_string(),
            TopicMeta {
                id,
                slug: slug.to_string(),
                title: title.to_string(),
                kind: kind.to_string(),
                status: "working".into(),
            },
        );
        id
    }

    fn apply_curation_plan(&mut self, plan: &CurationPlan) -> Value {
        let mut applied = Vec::new();
        for a in &plan.assignments {
            if a.create_topic {
                let slug = a
                    .topic_slug
                    .clone()
                    .unwrap_or_else(|| format!("topic-{}", a.topic_id));
                let title = a
                    .topic_title
                    .clone()
                    .unwrap_or_else(|| slug.clone());
                self.data.topics.entry(a.topic_id.to_string()).or_insert(TopicMeta {
                    id: a.topic_id,
                    slug,
                    title,
                    kind: if a.topic_id == UNORGANIZED_TOPIC_ID {
                        "backlog".into()
                    } else {
                        "os".into()
                    },
                    status: "working".into(),
                });
            }
            self.data.overlay.insert(a.msg_ref.clone(), a.topic_id);
            applied.push(json!({
                "msg_ref": a.msg_ref,
                "topic_id": a.topic_id,
                "topic_slug": a.topic_slug,
            }));

            // Open / update jobs per topic
            let kind = if a.topic_id == UNORGANIZED_TOPIC_ID {
                "general"
            } else {
                "os"
            };
            self.ensure_job_for_message(a.topic_id, kind, &a.msg_ref, a.topic_title.as_deref());
        }
        self.refresh_topic_statuses();
        self.persist();
        json!({ "assignments": applied, "overlay_size": self.data.overlay.len() })
    }

    fn ensure_job_for_message(
        &mut self,
        topic_id: u32,
        kind: &str,
        msg_ref: &str,
        title: Option<&str>,
    ) {
        if let Some(job) = self.data.jobs.iter_mut().find(|j| {
            j.topic_id == topic_id
                && matches!(
                    j.status,
                    JobStatus::Pending
                        | JobStatus::Planning
                        | JobStatus::AwaitingApproval
                        | JobStatus::Ready
                        | JobStatus::Unresolved
                )
        }) {
            if !job.msg_refs.iter().any(|m| m == msg_ref) {
                job.msg_refs.push(msg_ref.to_string());
            }
            job.updated_at = now_secs();
            return;
        }
        let status = if kind == "general" {
            JobStatus::Unresolved
        } else {
            JobStatus::Pending
        };
        let job_id = format!("job-{}-{}", topic_id, now_secs());
        self.data.jobs.push(SiJob {
            job_id,
            topic_id,
            status,
            kind: kind.to_string(),
            template_id: None,
            summary: title.map(|t| t.to_string()),
            plan: None,
            confirm_required: false,
            msg_refs: vec![msg_ref.to_string()],
            updated_at: now_secs(),
        });
    }

    fn refresh_topic_statuses(&mut self) {
        for t in self.data.topics.values_mut() {
            let jobs: Vec<_> = self
                .data
                .jobs
                .iter()
                .filter(|j| j.topic_id == t.id)
                .collect();
            if jobs.is_empty() {
                t.status = "idle".into();
                continue;
            }
            if jobs
                .iter()
                .any(|j| matches!(j.status, JobStatus::AwaitingApproval))
            {
                t.status = "needs_approval".into();
            } else if jobs.iter().any(|j| {
                matches!(
                    j.status,
                    JobStatus::Pending | JobStatus::Planning | JobStatus::Running
                )
            }) {
                t.status = "working".into();
            } else if jobs
                .iter()
                .any(|j| matches!(j.status, JobStatus::Unresolved))
            {
                t.status = "unresolved".into();
            } else {
                t.status = "idle".into();
            }
        }
    }

    pub fn overlay_get(&self, msg_ref: Option<&str>) -> Value {
        if let Some(m) = msg_ref {
            return json!({
                "msg_ref": m,
                "topic_id": self.data.overlay.get(m),
            });
        }
        json!({
            "overlay": self.data.overlay,
            "topics": self.data.topics.values().collect::<Vec<_>>(),
            "size": self.data.overlay.len(),
        })
    }

    pub fn overlay_topic_for(&self, msg_ref: &str) -> Option<u32> {
        self.data.overlay.get(msg_ref).copied()
    }

    /// Tag helper for SI replies: returns [[t:N]] for a job/topic.
    pub fn topic_tag(&self, topic_id: u32) -> String {
        format!("[[t:{topic_id}]]")
    }

    pub fn jobs_list(&self, topic_id: Option<u32>) -> Value {
        let jobs: Vec<_> = self
            .data
            .jobs
            .iter()
            .filter(|j| topic_id.map(|t| j.topic_id == t).unwrap_or(true))
            .map(|j| {
                json!({
                    "job_id": j.job_id,
                    "topic_id": j.topic_id,
                    "status": j.status.as_str(),
                    "kind": j.kind,
                    "template_id": j.template_id,
                    "summary": j.summary,
                    "confirm_required": j.confirm_required,
                    "msg_refs": j.msg_refs,
                    "plan": j.plan,
                    "updated_at": j.updated_at,
                })
            })
            .collect();
        let topics: Vec<_> = self
            .data
            .topics
            .values()
            .map(|t| {
                json!({
                    "id": t.id,
                    "slug": t.slug,
                    "title": t.title,
                    "kind": t.kind,
                    "status": t.status,
                })
            })
            .collect();
        json!({
            "jobs": jobs,
            "topics": topics,
            "pending_reassign": self.data.pending_reassign,
            "unorganized_topic_id": UNORGANIZED_TOPIC_ID,
        })
    }

    /// Stage B: attach OS plan to a job, or decline non-OS.
    pub fn job_plan_os(&mut self, job_id: &str, ask: &str) -> Value {
        let Some(idx) = self.data.jobs.iter().position(|j| j.job_id == job_id) else {
            return json!({ "ok": false, "error": "job not found" });
        };
        if self.data.jobs[idx].kind != "os" {
            self.data.jobs[idx].status = JobStatus::Unresolved;
            self.data.jobs[idx].summary =
                Some("Remote declines non-OS handling this phase; tracked locally.".into());
            self.data.jobs[idx].updated_at = now_secs();
            self.refresh_topic_statuses();
            self.persist();
            return json!({
                "ok": true,
                "declined": true,
                "status": "unresolved",
                "message": "non-OS job remains local unresolved; no Cache B put",
                "job": &self.data.jobs[idx],
            });
        }

        self.data.jobs[idx].status = JobStatus::Planning;
        self.data.jobs[idx].updated_at = now_secs();

        let classified = crate::inference_cache::classify_ask(ask);
        let Some((template_id, slots, confidence)) = classified else {
            self.data.jobs[idx].status = JobStatus::Unresolved;
            self.data.jobs[idx].kind = "general".into();
            self.data.jobs[idx].topic_id = UNORGANIZED_TOPIC_ID;
            for m in self.data.jobs[idx].msg_refs.clone() {
                self.data.overlay.insert(m, UNORGANIZED_TOPIC_ID);
            }
            self.refresh_topic_statuses();
            self.persist();
            return json!({
                "ok": true,
                "declined": true,
                "status": "unresolved",
                "message": "could not cognate OS routine; filed under Unorganized",
            });
        };

        let slots_v = Value::Object(slots);
        let lookup = crate::inference_cache::store().lookup(&template_id, &slots_v, None);
        let status = lookup
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("MISS");

        if status == "HIT" {
            let plan = lookup.get("plan").cloned();
            let confirm_required = plan
                .as_ref()
                .and_then(|p| p.get("confirm_required"))
                .and_then(|v| v.as_bool())
                .or_else(|| {
                    plan.as_ref()
                        .and_then(|p| p.get("steps"))
                        .and_then(|s| s.as_array())
                        .map(|steps| {
                            steps.iter().any(|st| {
                                st.get("confirm_required")
                                    .and_then(|v| v.as_bool())
                                    .unwrap_or(false)
                            })
                        })
                })
                .unwrap_or(false);
            self.data.jobs[idx].template_id = Some(template_id.clone());
            self.data.jobs[idx].plan = plan;
            self.data.jobs[idx].confirm_required = confirm_required;
            self.data.jobs[idx].summary = lookup
                .get("plan")
                .and_then(|p| p.get("summary"))
                .and_then(|v| v.as_str())
                .map(|s| s.to_string())
                .or_else(|| Some(format!("OS routine {template_id}")));
            self.data.jobs[idx].status = if confirm_required {
                JobStatus::AwaitingApproval
            } else {
                JobStatus::Ready
            };
            self.data.jobs[idx].updated_at = now_secs();
            self.refresh_topic_statuses();
            self.persist();
            return json!({
                "ok": true,
                "cache": "B",
                "lookup_status": "HIT",
                "source": lookup.get("source"),
                "confidence": confidence,
                "job": &self.data.jobs[idx],
                "topic_tag": self.topic_tag(self.data.jobs[idx].topic_id),
            });
        }

        // MISS — stay pending until backend responds (Groq/Bedrock/Akamai later)
        self.data.jobs[idx].template_id = Some(template_id);
        self.data.jobs[idx].status = JobStatus::Pending;
        self.data.jobs[idx].summary =
            Some("Awaiting backend for OS plan (pending until server responds)".into());
        self.data.jobs[idx].updated_at = now_secs();
        self.refresh_topic_statuses();
        self.persist();
        json!({
            "ok": true,
            "cache": "B",
            "lookup_status": "MISS",
            "status": "pending",
            "message": "OS miss — job stays pending until backend processes",
            "job": &self.data.jobs[idx],
            "topic_tag": self.topic_tag(self.data.jobs[idx].topic_id),
        })
    }

    pub fn job_approve(&mut self, job_id: &str, confirm: bool) -> Value {
        let Some(idx) = self.data.jobs.iter().position(|j| j.job_id == job_id) else {
            return json!({ "ok": false, "error": "job not found" });
        };
        if !confirm {
            return json!({
                "ok": false,
                "confirm_required": true,
                "executed": false,
                "message": "UI Approve required (confirm: true); chat 'yes' is not enough",
            });
        }
        if !matches!(
            self.data.jobs[idx].status,
            JobStatus::AwaitingApproval | JobStatus::Ready
        ) {
            return json!({
                "ok": false,
                "error": format!("job status is {}", self.data.jobs[idx].status.as_str()),
            });
        }
        self.data.jobs[idx].status = JobStatus::Running;
        self.data.jobs[idx].updated_at = now_secs();
        // Simulated completion — real MCP tool exec stays on os_* tools with confirm
        self.data.jobs[idx].status = JobStatus::Done;
        self.data.jobs[idx].updated_at = now_secs();
        self.refresh_topic_statuses();
        self.persist();
        json!({
            "ok": true,
            "executed": true,
            "mode": "approval_recorded",
            "message": "Approval bound; run named os_* MCP tools with confirm: true for side effects",
            "job": &self.data.jobs[idx],
            "topic_tag": self.topic_tag(self.data.jobs[idx].topic_id),
        })
    }

    pub fn job_cancel(&mut self, job_id: &str) -> Value {
        let Some(idx) = self.data.jobs.iter().position(|j| j.job_id == job_id) else {
            return json!({ "ok": false, "error": "job not found" });
        };
        self.data.jobs[idx].status = JobStatus::Cancelled;
        self.data.jobs[idx].updated_at = now_secs();
        self.refresh_topic_statuses();
        self.persist();
        json!({ "ok": true, "job": &self.data.jobs[idx] })
    }

    /// Propose topic reassignment — does not apply until authorize.
    pub fn topic_reassign_propose(&mut self, plan: TopicReassignPlan) -> Value {
        self.data.pending_reassign = Some(plan.clone());
        self.persist();
        json!({
            "ok": true,
            "awaiting_approval": true,
            "plan": {
                "tool": "si_topic_reassign",
                "confirm_required": true,
                "from_topic_id": plan.from_topic_id,
                "to_topic_id": plan.to_topic_id,
                "msg_refs": plan.msg_refs,
                "reason": plan.reason,
            },
            "message": "Authorize topic switch in SI panel before overlay changes",
        })
    }

    pub fn topic_reassign_authorize(&mut self, confirm: bool) -> Value {
        if !confirm {
            return json!({
                "ok": false,
                "confirm_required": true,
                "executed": false,
                "message": "topic switch requires confirm: true",
            });
        }
        let Some(plan) = self.data.pending_reassign.take() else {
            return json!({ "ok": false, "error": "no pending topic reassign" });
        };
        if plan.create_topic {
            let slug = plan
                .to_topic_slug
                .clone()
                .unwrap_or_else(|| format!("topic-{}", plan.to_topic_id));
            let title = plan
                .to_topic_title
                .clone()
                .unwrap_or_else(|| slug.clone());
            self.data.topics.insert(
                plan.to_topic_id.to_string(),
                TopicMeta {
                    id: plan.to_topic_id,
                    slug,
                    title,
                    kind: "os".into(),
                    status: "working".into(),
                },
            );
        }
        for m in &plan.msg_refs {
            self.data.overlay.insert(m.clone(), plan.to_topic_id);
        }
        for job in self.data.jobs.iter_mut() {
            if job.topic_id == plan.from_topic_id
                && job.msg_refs.iter().any(|r| plan.msg_refs.contains(r))
            {
                job.topic_id = plan.to_topic_id;
                job.updated_at = now_secs();
            }
        }
        self.refresh_topic_statuses();
        self.persist();
        json!({
            "ok": true,
            "executed": true,
            "plan": plan,
            "message": "Topic switch authorized; overlay updated",
        })
    }

    pub fn panel_snapshot(&self) -> Value {
        let pending: Vec<_> = self
            .data
            .jobs
            .iter()
            .filter(|j| {
                !matches!(
                    j.status,
                    JobStatus::Done | JobStatus::Cancelled | JobStatus::Failed
                )
            })
            .collect();
        json!({
            "generated_at": now_secs(),
            "topics": self.data.topics.values().collect::<Vec<_>>(),
            "jobs": pending,
            "overlay_size": self.data.overlay.len(),
            "outbox_pending": self.data.outbox.len(),
            "acked_through": self.data.acked_through,
            "pending_reassign": self.data.pending_reassign,
            "unorganized_topic_id": UNORGANIZED_TOPIC_ID,
            "curation": self.curation_stats(),
        })
    }

    pub fn curation_stats(&self) -> Value {
        json!({
            "rules": {
                "enabled": self.data.curation_rules.enabled,
                "cadence": self.data.curation_rules.cadence,
                "daily_hour_local": self.data.curation_rules.daily_hour_local,
            },
            "last_run_at": self.data.last_curation_run_at,
            "runs": self.data.curation_runs,
            "commits": self.data.curation_commits,
            "skips": self.data.curation_skips,
            "binary_skips": self.data.curation_binary_skips,
            "repo": crate::si_curation_worker::resolve_curation_repo()
                .display()
                .to_string(),
            "repos": crate::si_curation_worker::resolve_curation_repos(&self.data.curation_rules)
                .into_iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>(),
            "ipfs_policy": "pointer_only",
        })
    }

    pub fn curation_get_rules(&self) -> Value {
        json!({
            "rules": self.data.curation_rules,
            "last_run_at": self.data.last_curation_run_at,
            "stats": {
                "runs": self.data.curation_runs,
                "commits": self.data.curation_commits,
                "skips": self.data.curation_skips,
                "binary_skips": self.data.curation_binary_skips,
            },
            "defaults": {
                "cadence": "daily",
                "note": "Meaningful topic-batched commits with reasoned messages; not per-file archives"
            },
        })
    }

    pub fn curation_put_rules(&mut self, rules: Value, confirm: bool) -> Value {
        if !confirm {
            return json!({
                "ok": false,
                "confirm_required": true,
                "message": "si_curation_put_rules requires confirm: true",
            });
        }
        match serde_json::from_value::<CurationRules>(rules) {
            Ok(r) => {
                self.data.curation_rules = r;
                self.persist();
                json!({ "ok": true, "rules": self.data.curation_rules })
            }
            Err(e) => json!({ "ok": false, "error": e.to_string() }),
        }
    }

    /// C3 auto-commit cycle against allowlisted git roots (shell overlay + Desktop).
    pub fn curation_run_once(&mut self, message: Option<&str>, confirm: bool) -> Value {
        if !self.data.curation_rules.enabled {
            return json!({
                "ok": false,
                "skipped": true,
                "message": "curation disabled in rules",
            });
        }
        if !confirm {
            let roots: Vec<String> =
                crate::si_curation_worker::resolve_curation_repos(&self.data.curation_rules)
                    .into_iter()
                    .map(|p| p.display().to_string())
                    .collect();
            return json!({
                "ok": false,
                "confirm_required": true,
                "executed": false,
                "plan": {
                    "tool": "si_curation_run_once",
                    "confirm_required": true,
                    "summary": "Would batch dirty allowlisted paths (shell overlay + Desktop) into reasoned commits",
                    "repo": crate::si_curation_worker::resolve_curation_repo()
                        .display()
                        .to_string(),
                    "repos": roots,
                    "path_allow": self.data.curation_rules.path_allow,
                },
            });
        }
        let hour = crate::si_curation_worker::local_hour_now_public();
        if crate::si_curation_worker::in_quiet_hours(
            self.data.curation_rules.quiet_hours.as_deref(),
            hour,
        ) {
            self.data.curation_skips += 1;
            self.persist();
            return json!({
                "ok": true,
                "executed": true,
                "skipped": true,
                "reason": "quiet_hours",
                "hour": hour,
                "mode": "host",
            });
        }
        let msg = message
            .map(|s| s.to_string())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                if self.data.curation_rules.reasoned_messages {
                    format!(
                        "curation: daily file-history batch ({})",
                        self.data.curation_rules.cadence
                    )
                } else {
                    "curation: checkpoint".into()
                }
            });
        let cycle =
            crate::si_curation_worker::run_curation_cycle(&self.data.curation_rules, &msg);
        let ok = cycle.get("ok").and_then(|v| v.as_bool()).unwrap_or(false);
        let executed = cycle
            .get("executed")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        self.data.curation_runs += 1;
        // Count per-root commits when dual-root aggregate is present.
        let commit_n = cycle
            .get("repos")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter(|r| r.get("committed").and_then(|v| v.as_bool()).unwrap_or(false))
                    .count() as u64
            })
            .unwrap_or_else(|| {
                if cycle.get("committed").and_then(|v| v.as_bool()).unwrap_or(false) {
                    1
                } else {
                    0
                }
            });
        self.data.curation_commits += commit_n;
        if cycle.get("skipped").and_then(|v| v.as_bool()).unwrap_or(false) {
            self.data.curation_skips += 1;
        }
        if let Some(bins) = cycle.get("skipped_binaries").and_then(|v| v.as_array()) {
            self.data.curation_binary_skips += bins.len() as u64;
        }
        if ok && executed {
            self.data.last_curation_run_at = now_secs();
        }
        let topic_id = 8u32;
        self.ensure_job_for_message(topic_id, "os", "curation-run", Some("File history"));
        if let Some(job) = self.data.jobs.iter_mut().rev().find(|j| j.topic_id == topic_id) {
            job.template_id = Some("os.curation.run".into());
            job.summary = Some(msg.clone());
            job.status = if ok {
                JobStatus::Done
            } else {
                JobStatus::Failed
            };
            job.confirm_required = false;
            job.plan = Some(json!({
                "summary": msg,
                "steps": [
                    { "tool": "os_git_status", "confirm_required": false },
                    { "tool": "os_git_add", "confirm_required": true },
                    { "tool": "os_git_commit", "args": { "message": msg }, "confirm_required": true }
                ],
                "mode": cycle.get("mode").cloned().unwrap_or(json!("host")),
                "cadence": self.data.curation_rules.cadence,
                "path_allow": self.data.curation_rules.path_allow,
                "cycle": cycle.clone(),
            }));
            job.updated_at = now_secs();
        }
        self.refresh_topic_statuses();
        self.persist();
        let mut out = cycle;
        if let Some(obj) = out.as_object_mut() {
            obj.insert("last_run_at".into(), json!(self.data.last_curation_run_at));
            obj.insert("cadence".into(), json!(self.data.curation_rules.cadence));
            obj.insert("topic_tag".into(), json!(self.topic_tag(topic_id)));
            if !obj.contains_key("message") {
                obj.insert("message".into(), json!(msg));
            }
        }
        out
    }
}

fn default_topics() -> HashMap<String, TopicMeta> {
    let mut m = HashMap::new();
    let defs = [
        (0u32, "general", "General", "family"),
        (1, "system-health", "System health", "family"),
        (2, "files", "Files", "family"),
        (3, "packages", "Packages", "family"),
        (4, "updates", "Updates", "family"),
        (5, "power", "Power", "family"),
        (
            UNORGANIZED_TOPIC_ID,
            UNORGANIZED_SLUG,
            "Unorganized",
            "backlog",
        ),
        (7, "finder", "Finder", "family"),
        (8, "file-history", "File history", "family"),
        (9, "network", "Network", "family"),
        (10, "apps", "Apps", "family"),
        (11, "devices", "Devices", "family"),
        (12, "storage", "Storage", "family"),
        (13, "security", "Security", "family"),
    ];
    for (id, slug, title, kind) in defs {
        m.insert(
            id.to_string(),
            TopicMeta {
                id,
                slug: slug.into(),
                title: title.into(),
                kind: kind.into(),
                status: "idle".into(),
            },
        );
    }
    m
}

struct Family {
    slug: String,
    title: String,
}

fn family_title(slug: &str) -> &'static str {
    match slug {
        "packages" => "Packages",
        "power" => "Power",
        "system-health" => "System health",
        "files" => "Files",
        "finder" => "Finder",
        "file-history" => "File history",
        "updates" => "Updates",
        "network" => "Network",
        "apps" => "Apps",
        "devices" => "Devices",
        "storage" => "Storage",
        "security" => "Security",
        "general" => "General",
        UNORGANIZED_SLUG => "Unorganized",
        _ => "General",
    }
}

fn make_family(slug: &str) -> Family {
    Family {
        slug: slug.into(),
        title: family_title(slug).into(),
    }
}

/// Phrase → family assists for domains without (or ahead of) seed templates.
/// Also overrides disk-space asks that classify as `os.sys.status`.
fn phrase_family_assist(text: &str) -> Option<&'static str> {
    let lower = text.to_ascii_lowercase();
    if lower.contains("disk space")
        || lower.contains("free space")
        || lower.contains("how much disk")
        || (lower.contains("mount")
            && (lower.contains("usb") || lower.contains("drive") || lower.contains("disk")))
        || (lower.contains("usb")
            && (lower.contains("drive") || lower.contains("mount") || lower.contains("stick")))
    {
        return Some("storage");
    }
    if lower.contains("device apps")
        || lower.contains("host bridge")
        || lower.contains("host-bridge")
        || lower.contains("peripheral")
        || (lower.contains("from device") && lower.contains("app"))
    {
        return Some("devices");
    }
    if lower.contains("firewall")
        || lower.contains("who can access")
        || lower.contains("security status")
        || (lower.contains("credential")
            && (lower.contains("status") || lower.contains("check") || lower.contains("who")))
    {
        return Some("security");
    }
    if (lower.contains("this computer")
        || lower.contains("my computer")
        || lower.contains("this machine"))
        && (lower.contains("help") || lower.contains("assist"))
    {
        return Some("general");
    }
    None
}

fn family_for_curation(text: &str, template_id: Option<&str>) -> Option<Family> {
    if let Some(slug) = phrase_family_assist(text) {
        return Some(make_family(slug));
    }
    template_id.map(template_family)
}

fn template_family(template_id: &str) -> Family {
    let slug = if template_id.starts_with("os.pkg.update") {
        "updates"
    } else if template_id.starts_with("os.pkg") {
        "packages"
    } else if template_id.starts_with("os.sys.shutdown") || template_id.starts_with("os.sys.restart")
    {
        "power"
    } else if template_id.starts_with("os.apps")
        || template_id.starts_with("os.receiver")
        || template_id.starts_with("os.mesh.receiver")
    {
        "apps"
    } else if template_id.starts_with("os.net") || template_id.starts_with("os.wifi") {
        "network"
    } else if template_id.starts_with("os.devices") {
        "devices"
    } else if template_id.starts_with("os.storage") {
        "storage"
    } else if template_id.starts_with("os.security") {
        "security"
    } else if template_id.starts_with("os.sys")
        || template_id.starts_with("os.settings")
        || template_id.starts_with("os.mesh")
    {
        "system-health"
    } else if template_id.starts_with("os.curation") || template_id.starts_with("os.git") {
        "file-history"
    } else if template_id.starts_with("os.fs.find") || template_id.starts_with("os.finder") {
        "finder"
    } else if template_id.starts_with("os.fs") {
        "files"
    } else if template_id.contains("update") {
        "updates"
    } else {
        "general"
    };
    make_family(slug)
}

fn static_family_topic_id(slug: &str) -> Option<u32> {
    match slug {
        "general" => Some(0),
        "system-health" => Some(1),
        "files" => Some(2),
        "packages" => Some(3),
        "updates" => Some(4),
        "power" => Some(5),
        UNORGANIZED_SLUG => Some(UNORGANIZED_TOPIC_ID),
        "finder" => Some(7),
        "file-history" => Some(8),
        "network" => Some(9),
        "apps" => Some(10),
        "devices" => Some(11),
        "storage" => Some(12),
        "security" => Some(13),
        _ => None,
    }
}

fn curation_cache_key(refs: &[(String, String)]) -> String {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut h = DefaultHasher::new();
    for (r, t) in refs {
        r.hash(&mut h);
        normalize_for_cache(t).hash(&mut h);
    }
    format!("curate-{:x}", h.finish())
}

fn normalize_for_cache(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

struct SanitizeResult {
    text: String,
    redacted: bool,
}

fn sanitize_line(text: &str) -> SanitizeResult {
    let mut out = text.to_string();
    let mut redacted = false;
    // Strip common secrets / absolute home paths for outbound deltas
    let patterns = [
        (r"(?i)(api[_-]?key|token|password|secret)\s*[:=]\s*\S+", "[REDACTED]"),
        (r"(?i)Bearer\s+\S+", "Bearer [REDACTED]"),
    ];
    for (pat, repl) in patterns {
        if let Ok(re) = regex_lite_replace(&out, pat, repl) {
            if re != out {
                redacted = true;
                out = re;
            }
        }
    }
    // Home paths
    if let Ok(home) = std::env::var("HOME") {
        if !home.is_empty() && out.contains(&home) {
            out = out.replace(&home, "~");
            redacted = true;
        }
    }
    // Collapse /home/user style
    let mut rebuilt = String::new();
    for part in out.split_whitespace() {
        if part.starts_with("/home/") && part.matches('/').count() >= 2 {
            rebuilt.push('~');
            if let Some(rest) = part.strip_prefix("/home/") {
                if let Some(idx) = rest.find('/') {
                    rebuilt.push_str(&rest[idx..]);
                }
            }
            redacted = true;
        } else {
            if !rebuilt.is_empty() {
                rebuilt.push(' ');
            }
            rebuilt.push_str(part);
        }
    }
    if !rebuilt.is_empty() {
        out = rebuilt;
    }
    SanitizeResult { text: out, redacted }
}

fn regex_lite_replace(input: &str, _pat: &str, repl: &str) -> Result<String, ()> {
    // Avoid pulling regex crate — simple case-insensitive token redaction
    let lower = input.to_ascii_lowercase();
    let keys = ["api_key", "apikey", "api-key", "token", "password", "secret"];
    let mut out = input.to_string();
    for k in keys {
        if let Some(idx) = lower.find(k) {
            let rest = &lower[idx + k.len()..];
            let trimmed = rest.trim_start();
            if trimmed.starts_with(':') || trimmed.starts_with('=') {
                // replace from key through next whitespace
                let start = idx;
                let mut end = idx + k.len();
                let bytes: Vec<char> = input.chars().collect();
                while end < bytes.len() && !bytes[end].is_whitespace() {
                    end += 1;
                }
                // include value after =/:
                let after_key = idx + k.len();
                let mut val_start = after_key;
                while val_start < bytes.len()
                    && (bytes[val_start].is_whitespace()
                        || bytes[val_start] == ':'
                        || bytes[val_start] == '=')
                {
                    val_start += 1;
                }
                let mut val_end = val_start;
                while val_end < bytes.len() && !bytes[val_end].is_whitespace() {
                    val_end += 1;
                }
                if val_end > val_start {
                    let prefix: String = bytes[..start].iter().collect();
                    let mid: String = bytes[start..val_start].iter().collect();
                    let suffix: String = bytes[val_end..].iter().collect();
                    out = format!("{prefix}{mid}{repl}{suffix}");
                    return Ok(out);
                }
                let _ = end;
            }
        }
    }
    if lower.contains("bearer ") {
        if let Some(idx) = lower.find("bearer ") {
            let bytes: Vec<char> = input.chars().collect();
            let mut end = idx + "bearer ".len();
            while end < bytes.len() && !bytes[end].is_whitespace() {
                end += 1;
            }
            let prefix: String = bytes[..idx].iter().collect();
            let suffix: String = bytes[end..].iter().collect();
            return Ok(format!("{prefix}Bearer {repl}{suffix}"));
        }
    }
    Ok(out)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn read_console(path: &Path) -> Option<PersistConsole> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str(&raw).ok()
}

fn write_console(path: &Path, data: &PersistConsole) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let raw = serde_json::to_string_pretty(data).map_err(|e| e.to_string())?;
    fs::write(path, raw).map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    static N: AtomicU64 = AtomicU64::new(0);

    fn unique_state() -> PathBuf {
        let n = N.fetch_add(1, Ordering::SeqCst);
        std::env::temp_dir().join(format!("si-console-state-test-{n}.json"))
    }

    fn fresh() -> SiConsoleState {
        let path = unique_state();
        let _ = fs::remove_file(&path);
        std::env::set_var("RELAY_SI_CONSOLE_STATE_PATH", &path);
        SiConsoleState::load_or_default(path)
    }

    #[test]
    fn sanitize_redacts_token() {
        let s = sanitize_line("install firefox api_key=sk-secret-value now");
        assert!(s.redacted);
        assert!(!s.text.contains("sk-secret-value"));
    }

    #[test]
    fn outbox_delta_and_ack() {
        let mut st = fresh();
        st.outbox_append(&[
            LogLine {
                msg_ref: "m1".into(),
                text: "Install Firefox".into(),
                nick: "ari".into(),
                ts: 1,
            },
            LogLine {
                msg_ref: "m2".into(),
                text: "also chrome".into(),
                nick: "ari".into(),
                ts: 2,
            },
        ]);
        let d = st.outbox_delta();
        assert_eq!(d["count"], 2);
        st.outbox_ack("m1");
        let d2 = st.outbox_delta();
        assert_eq!(d2["count"], 1);
        assert_eq!(d2["lines"][0]["msg_ref"], "m2");
    }

    #[test]
    fn curate_batch_assigns_m1_and_m2_same_topic() {
        let mut st = fresh();
        let lines = vec![
            json!({"msg_ref": "m1", "text": "Install Firefox"}),
            json!({"msg_ref": "m2", "text": "install chromium too"}),
        ];
        let res = st.curate_topics(&lines, true);
        let plan = res.get("plan").unwrap();
        let assigns = plan.get("assignments").unwrap().as_array().unwrap();
        assert_eq!(assigns.len(), 2);
        let t1 = assigns[0]["topic_id"].as_u64().unwrap();
        let t2 = assigns[1]["topic_id"].as_u64().unwrap();
        assert_eq!(t1, t2, "M2 must share topic with M1 in same delta");
        assert_eq!(st.overlay_topic_for("m1"), Some(t1 as u32));
        assert_eq!(st.overlay_topic_for("m2"), Some(t2 as u32));
    }

    #[test]
    fn non_os_goes_unorganized_no_os_cache_kind() {
        let mut st = fresh();
        let lines = vec![json!({"msg_ref": "m9", "text": "What is the meaning of life?"})];
        let res = st.curate_topics(&lines, true);
        let assigns = res["plan"]["assignments"].as_array().unwrap();
        assert_eq!(assigns[0]["topic_id"], UNORGANIZED_TOPIC_ID);
        let jobs = st.jobs_list(Some(UNORGANIZED_TOPIC_ID));
        let list = jobs["jobs"].as_array().unwrap();
        assert!(!list.is_empty());
        assert_eq!(list[0]["status"], "unresolved");
        assert_eq!(list[0]["kind"], "general");
    }

    #[test]
    fn curation_cache_a_hit() {
        let mut st = fresh();
        let lines = vec![json!({"msg_ref": "a1", "text": "Shut down"})];
        let first = st.curate_topics(&lines, true);
        assert_eq!(first["status"], "MISS");
        // Re-seed outbox-equivalent by calling with same logical key lines again
        let mut st2 = fresh();
        // Prime cache by inserting same key
        let _ = st2.curate_topics(&lines, true);
        let second = st2.curate_topics(&lines, true);
        assert_eq!(second["status"], "HIT");
        assert_eq!(second["source"], "cache_a");
    }

    #[test]
    fn topic_switch_requires_confirm() {
        let mut st = fresh();
        let lines = vec![json!({"msg_ref": "x1", "text": "Install Firefox"})];
        let _ = st.curate_topics(&lines, true);
        let tid = st.overlay_topic_for("x1").unwrap();
        st.topic_reassign_propose(TopicReassignPlan {
            from_topic_id: tid,
            to_topic_id: UNORGANIZED_TOPIC_ID,
            msg_refs: vec!["x1".into()],
            reason: "not packages".into(),
            create_topic: false,
            to_topic_slug: None,
            to_topic_title: None,
        });
        let denied = st.topic_reassign_authorize(false);
        assert_eq!(denied["confirm_required"], true);
        let ok = st.topic_reassign_authorize(true);
        assert_eq!(ok["executed"], true);
        assert_eq!(st.overlay_topic_for("x1"), Some(UNORGANIZED_TOPIC_ID));
    }

    #[test]
    fn finder_and_file_history_topics_from_curate() {
        let mut st = fresh();
        let find = st.curate_topics(&[json!({"msg_ref": "f1", "text": "Find files named budget"})], true);
        assert_eq!(find["plan"]["assignments"][0]["topic_id"], 7);
        let hist = st.curate_topics(
            &[json!({"msg_ref": "h1", "text": "Run curation for file history"})],
            true,
        );
        assert_eq!(hist["plan"]["assignments"][0]["topic_id"], 8);
    }

    #[test]
    fn taxonomy_static_families_cover_computer_asks() {
        let cases = [
            ("Help with this computer", "general", 0u32),
            ("System status", "system-health", 1),
            ("Delete ~/Downloads/old.zip", "files", 2),
            ("Install Firefox", "packages", 3),
            ("Update packages", "updates", 4),
            ("Shut down the computer", "power", 5),
            ("What is the capital of France?", "unorganized", UNORGANIZED_TOPIC_ID),
            ("Find files named budget", "finder", 7),
            ("Git status", "file-history", 8),
            ("List Wi-Fi networks", "network", 9),
            ("List installed apps", "apps", 10),
            ("Enter receiver mode", "apps", 10),
            ("Open Cursor from Device apps", "devices", 11),
            ("How much disk space is left?", "storage", 12),
            ("Check firewall status", "security", 13),
        ];
        for (ask, slug, id) in cases {
            let mut st = fresh();
            let res = st.curate_topics(&[json!({"msg_ref": "t1", "text": ask})], true);
            let a = &res["plan"]["assignments"][0];
            assert_eq!(a["topic_id"], id, "ask={ask}");
            assert_eq!(a["topic_slug"], slug, "ask={ask}");
            assert_eq!(static_family_topic_id(slug), Some(id));
            assert_eq!(family_title(slug), a["topic_title"].as_str().unwrap());
        }
        assert_eq!(template_family("os.net.wifi_list").slug, "network");
        assert_eq!(template_family("os.apps.list").slug, "apps");
        assert_eq!(template_family("os.mesh.receiver_enter").slug, "apps");
        assert_eq!(template_family("os.mesh.status").slug, "system-health");
        assert_eq!(template_family("os.pkg.update").slug, "updates");
        assert_eq!(template_family("os.pkg.install").slug, "packages");
    }

    #[test]
    fn taxonomy_batch_network_apps_stay_different() {
        let mut st = fresh();
        let lines = vec![
            json!({"msg_ref": "n1", "text": "List Wi-Fi networks"}),
            json!({"msg_ref": "a1", "text": "List installed apps"}),
        ];
        let res = st.curate_topics(&lines, true);
        let assigns = res["plan"]["assignments"].as_array().unwrap();
        assert_eq!(assigns[0]["topic_slug"], "network");
        assert_eq!(assigns[1]["topic_slug"], "apps");
        assert_ne!(assigns[0]["topic_id"], assigns[1]["topic_id"]);
    }

    #[test]
    fn taxonomy_unknown_family_creates_dynamic_once_then_reuses() {
        let mut st = fresh();
        assert_eq!(static_family_topic_id("custom-widgets"), None);
        let tid = st.alloc_topic("custom-widgets", "Custom widgets", "os");
        assert!(tid >= 100);
        let tid2 = st.alloc_topic("custom-widgets", "Custom widgets", "os");
        assert_eq!(tid, tid2, "second ask must reuse dynamic topic");
        let count = st
            .data
            .topics
            .values()
            .filter(|t| t.slug == "custom-widgets")
            .count();
        assert_eq!(count, 1);
    }

    #[test]
    fn taxonomy_reassign_across_families_requires_confirm() {
        let mut st = fresh();
        let _ = st.curate_topics(
            &[json!({"msg_ref": "x1", "text": "List Wi-Fi networks"})],
            true,
        );
        let from = st.overlay_topic_for("x1").unwrap();
        assert_eq!(from, 9);
        st.topic_reassign_propose(TopicReassignPlan {
            from_topic_id: from,
            to_topic_id: 10,
            msg_refs: vec!["x1".into()],
            reason: "actually apps".into(),
            create_topic: false,
            to_topic_slug: None,
            to_topic_title: None,
        });
        let denied = st.topic_reassign_authorize(false);
        assert_eq!(denied["confirm_required"], true);
        assert_eq!(st.overlay_topic_for("x1"), Some(9));
        let ok = st.topic_reassign_authorize(true);
        assert_eq!(ok["executed"], true);
        assert_eq!(st.overlay_topic_for("x1"), Some(10));
    }

    #[test]
    fn taxonomy_default_topics_include_0_through_13() {
        let topics = default_topics();
        for id in 0u32..=13 {
            assert!(
                topics.contains_key(&id.to_string()),
                "missing static topic {id}"
            );
        }
        assert_eq!(topics.len(), 14);
    }

    #[test]
    fn curation_run_once_requires_confirm_then_executes() {
        let mut st = fresh();
        let denied = st.curation_run_once(Some("test batch"), false);
        assert_eq!(denied["confirm_required"], true);

        // Point at a temp overlay so host git does not touch ~/.clevos/shell.
        let n = N.fetch_add(1, Ordering::SeqCst);
        let repo = std::env::temp_dir().join(format!("si-console-curation-repo-{n}"));
        let _ = fs::remove_dir_all(&repo);
        fs::create_dir_all(&repo).unwrap();
        std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&repo)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.email", "si@clevos.test"])
            .current_dir(&repo)
            .status()
            .unwrap();
        std::process::Command::new("git")
            .args(["config", "user.name", "SI Curation"])
            .current_dir(&repo)
            .status()
            .unwrap();
        fs::write(repo.join("smoke.txt"), "console curation\n").unwrap();
        std::env::set_var("RELAY_SI_CURATION_REPO", &repo);

        let ok = st.curation_run_once(Some("test batch"), true);
        assert_eq!(ok["executed"], true);
        assert_eq!(ok["mode"], "host");
        assert_eq!(ok["committed"], true);
        assert!(ok["last_run_at"].as_u64().unwrap() > 0);
        let rules = st.curation_get_rules();
        assert_eq!(rules["rules"]["cadence"], "daily");
        assert_eq!(rules["rules"]["path_allow"][0], "~/.clevos/shell/**");
        assert_eq!(rules["rules"]["path_allow"][1], "~/Desktop/**");
        let _ = fs::remove_dir_all(&repo);
        std::env::remove_var("RELAY_SI_CURATION_REPO");
    }

    #[test]
    fn job_approve_requires_ui_confirm() {
        let mut st = fresh();
        let lines = vec![json!({"msg_ref": "p1", "text": "Shut down"})];
        let _ = st.curate_topics(&lines, true);
        let jobs = st.jobs_list(None);
        let job_id = jobs["jobs"][0]["job_id"].as_str().unwrap().to_string();
        let planned = st.job_plan_os(&job_id, "Shut down");
        assert_eq!(planned["lookup_status"], "HIT");
        let denied = st.job_approve(&job_id, false);
        assert_eq!(denied["confirm_required"], true);
        let ok = st.job_approve(&job_id, true);
        assert_eq!(ok["executed"], true);
    }
}
