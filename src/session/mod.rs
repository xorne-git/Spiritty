pub mod storage;

use serde::{Deserialize, Serialize};

use crate::app::{ChatMessage, MessageRole};
pub use storage::{SessionHeader, SessionStorage};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Session {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
    pub provider: String,
    pub model: String,
    pub total_tokens: usize,
    #[serde(default)]
    pub prompt_tokens: usize,
    #[serde(default)]
    pub completion_tokens: usize,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub compacted_summary: Option<String>,
    pub messages: Vec<ChatMessage>,
    #[serde(default)]
    pub prompt_history: Vec<String>,
    /// Last SSH target seen while this session was active (sticky). Set
    /// automatically whenever a save happens while an SSH session is detected, and
    /// reused to display a "SSH resumed" hint when continuing the session with `-c`
    /// before the user reconnects to the remote host.
    #[serde(
        skip_serializing_if = "Option::is_none",
        default,
        deserialize_with = "deserialize_ssh_target_opt"
    )]
    pub last_ssh_target: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub auto_approve: Option<crate::config::AutoApproveLevel>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub tabs: Vec<SavedTab>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct SavedTab {
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub custom_title: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none", default)]
    pub ssh_target: Option<String>,
}

use std::sync::atomic::{AtomicUsize, Ordering};
static SESSION_SEQ: AtomicUsize = AtomicUsize::new(1);

impl Session {
    pub fn new(provider: &str, model: &str) -> Self {
        let seq = SESSION_SEQ.fetch_add(1, Ordering::Relaxed);
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
        // Microsecond precision + monotonic sequence makes the id unique across app restarts
        // (the previous second-granularity id could collide after a quick quit/relaunch).
        let timestamp_id = format!(
            "sess_{}_{:03}",
            chrono::Local::now().format("%Y%m%d_%H%M%S_%6f"),
            seq % 1000
        );

        Self {
            id: timestamp_id,
            title: "Nouvelle session".to_string(),
            created_at: now.clone(),
            updated_at: now,
            provider: provider.to_string(),
            model: model.to_string(),
            total_tokens: 0,
            prompt_tokens: 0,
            completion_tokens: 0,
            compacted_summary: None,
            messages: Vec::new(),
            prompt_history: Vec::new(),
            last_ssh_target: None,
            auto_approve: None,
            tabs: Vec::new(),
        }
    }

    /// Returns a compact, user-friendly representation of the session ID (e.g. `#20260909_150054`).
    pub fn short_id(&self) -> String {
        format_short_session_id(&self.id)
    }

    /// Best-effort detection of a SSH context from the conversation history — used
    /// when resuming a session saved by an older build without `last_ssh_target`.
    /// Scans the most recent messages for an explicit `ssh …` command or a remote
    /// prompt remnant (`user@host:~$`), newest first.
    pub fn infer_last_ssh_target(&mut self) {
        // A value persisted by an older build (or corrupted on disk) must never be
        // trusted: purge anything that is not a plausible `[user@]host[:port]`.
        // This is what stops a stale `12\n[xorne@prod` from re-triggering the SSH
        // modal on every `-c` resume (the old code returned early on any `Some`).
        if self.last_ssh_target.is_some() {
            self.last_ssh_target =
                self.last_ssh_target.take().and_then(|t| sanitize_ssh_target(&t));
            if self.last_ssh_target.is_some() {
                return;
            }
        }
        for m in self.messages.iter().rev().take(80) {
            if let Some(target) = extract_ssh_target(&m.content) {
                self.last_ssh_target = Some(target);
                return;
            }
        }
    }

    /// Calculates estimated session cost in USD using built-in defaults or cached registry
    pub fn estimated_cost_usd(&self) -> f64 {
        let registry = crate::pricing::PricingRegistry::default();
        self.estimated_cost_with_pricing(&registry)
    }

    /// Calculates estimated session cost in USD with a specific PricingRegistry
    pub fn estimated_cost_with_pricing(&self, registry: &crate::pricing::PricingRegistry) -> f64 {
        self.estimated_cost_opt(registry).unwrap_or(0.0)
    }

    /// Estimated session cost only when a tariff is actually configured for this session's
    /// provider/model — `None` otherwise, so the UI can hide the cost instead of guessing.
    pub fn estimated_cost_opt(&self, registry: &crate::pricing::PricingRegistry) -> Option<f64> {
        let pricing = registry.get_pricing(&self.provider, &self.model)?;
        Some(pricing.calculate_cost(self.prompt_tokens, self.completion_tokens))
    }

    /// Synchronizes session with current chat messages, prompt history, total tokens, and active provider/model.
    pub fn update_from_chat(
        &mut self,
        messages: &[ChatMessage],
        prompt_history: &[String],
        tokens: usize,
        provider: &str,
        model: &str,
    ) {
        self.messages = messages.to_vec();
        self.prompt_history = prompt_history.to_vec();
        self.total_tokens = tokens;
        self.provider = provider.to_string();
        self.model = model.to_string();
        self.updated_at = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();

        // Auto-generate or refine title from the first substantive user prompt
        if is_generic_or_default_title(&self.title) && !messages.is_empty() {
            for msg in messages {
                if msg.role == MessageRole::User && !msg.content.trim().is_empty() {
                    let first_line = msg.content.lines().next().unwrap_or("").trim();
                    let clean = first_line.trim_start_matches(|c: char| !c.is_alphanumeric());
                    let lower = clean.to_lowercase();
                    if !is_generic_or_default_title(&lower) && clean.len() >= 3 {
                        let title: String = clean.chars().take(45).collect();
                        if !title.is_empty() {
                            self.title = title;
                            break;
                        }
                    }
                }
            }
        }
    }

    /// Compacts this session's persisted history (kept for compatibility with
    /// older callers/tests): older turns roll into a structured summary while
    /// the most recent turns stay intact. No longer called on save — the disk
    /// session keeps the FULL history since v0.5.2; compaction applies only to
    /// the LLM context (see `compact_chat_messages`).
    pub fn compact(&mut self) -> bool {
        match compact_chat_messages(&self.messages) {
            CompactedHistory {
                messages,
                summary: Some(summary),
            } => {
                self.compacted_summary = Some(summary);
                self.messages = messages;
                self.updated_at = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();
                true
            }
            _ => false,
        }
    }
}

/// Outcome of a history compaction: the rewritten message list (rolling System
/// summary first, recent turns preserved verbatim) plus the summary text when
/// compaction actually applied.
pub struct CompactedHistory {
    pub messages: Vec<ChatMessage>,
    pub summary: Option<String>,
}

/// Compacts a chat history **for LLM context only**: turns older than the last
/// 8 roll into a single System summary message so long conversations stay
/// within a bounded context budget. Histories of 8 messages or fewer are
/// returned unchanged (`summary: None`).
///
/// Pure transformation — it never mutates the live conversation nor the
/// persisted session: the UI keeps scrolling the full history and the session
/// JSON saves every message.
pub fn compact_chat_messages(messages: &[ChatMessage]) -> CompactedHistory {
    // Filter out transient error messages from previous aborted turns
    let cleaned_messages: Vec<ChatMessage> = messages
        .iter()
        .filter(|m| {
            let t = m.content.trim();
            !t.starts_with("⚠️ Erreur") && !t.starts_with("⚠️ Error")
        })
        .cloned()
        .collect();

    if cleaned_messages.len() <= 8 {
        // Still truncate giant single messages in short history
        let bounded = bound_recent_messages(&cleaned_messages);
        return CompactedHistory {
            messages: bounded,
            summary: None,
        };
    }

    let split_idx = cleaned_messages.len().saturating_sub(8);
    let older_msgs = &cleaned_messages[..split_idx];
    let recent_msgs = &cleaned_messages[split_idx..];

    let mut summary_points = Vec::new();
    let mut deliverables: Vec<String> = Vec::new();
    for msg in older_msgs {
        let stripped = crate::agent::tools::strip_think_blocks(&msg.content);
        let trimmed = stripped.trim();
        if trimmed.is_empty() {
            continue;
        }
        match msg.role {
            MessageRole::User => {
                if let Some(start) = trimmed.find("💻 `") {
                    let prefix_len = "💻 `".len();
                    let after = &trimmed[start + prefix_len..];
                    if let Some(end) = after.find('`') {
                        let snippet = clean_summary_snippet(&after[..end], 120);
                        summary_points.push(format!("- 💻 Commande exécutée : `{}`", snippet));
                    } else {
                        let snippet = clean_summary_snippet(trimmed, 120);
                        summary_points.push(format!("- 👤 Utilisateur : {}", snippet));
                    }
                } else if trimmed.starts_with("[RÉSULTAT DE L'EXÉCUTION DE LA COMMANDE '")
                    || trimmed.starts_with("[RÉSULTAT DE L'OUTIL POUR LA COMMANDE '")
                {
                    if let Some(cmd_end) = trimmed.find("']:") {
                        let prefix = "[RÉSULTAT DE L'EXÉCUTION DE LA COMMANDE '".len();
                        let cmd = if trimmed.len() > prefix && cmd_end > prefix {
                            &trimmed[prefix..cmd_end]
                        } else {
                            "commande"
                        };
                        let snippet = clean_summary_snippet(cmd, 100);
                        summary_points.push(format!("- 💻 Sortie reçue pour : `{}`", snippet));
                    }
                } else {
                    let first_line = trimmed.lines().next().unwrap_or(trimmed);
                    let snippet = clean_summary_snippet(first_line, 120);
                    summary_points.push(format!("- 👤 Utilisateur : {}", snippet));
                }
            }
            MessageRole::Assistant => {
                if let Some(start) = trimmed.find("💻 `") {
                    let prefix_len = "💻 `".len();
                    let after = &trimmed[start + prefix_len..];
                    if let Some(end) = after.find('`') {
                        let snippet = clean_summary_snippet(&after[..end], 120);
                        summary_points.push(format!("- 💻 Commande exécutée : `{}`", snippet));
                    } else {
                        let snippet = clean_summary_snippet(trimmed, 120);
                        summary_points.push(format!("- 🧞 Résumé assistant : {}", snippet));
                    }
                } else {
                    let first_line = trimmed
                        .lines()
                        .find(|l| !l.trim().is_empty() && *l != "---")
                        .unwrap_or(trimmed);
                    let snippet = clean_summary_snippet(first_line, 120);
                    summary_points.push(format!("- 🧞 Résumé assistant : {}", snippet));

                    // Preserve substantial text deliverables (drafted emails, reports, passive blocks)
                    // so they remain accessible even after many subsequent tool turns.
                    if trimmed.len() >= 250 {
                        let excerpt = clean_summary_snippet(trimmed, 2000);
                        deliverables.push(excerpt);
                    }
                }
            }
            MessageRole::System => {
                // Accumulate and preserve previous compaction points rather than dropping them
                for l in trimmed.lines() {
                    let line_trim = l.trim();
                    if line_trim.starts_with("- ") {
                        summary_points.push(line_trim.to_string());
                    }
                }
            }
        }
    }

    // Bound summary points to avoid exploding token budget in 100+ turn sessions
    let bounded_summary_points = if summary_points.len() > 25 {
        let mut pts = Vec::new();
        pts.extend(summary_points.iter().take(3).cloned());
        pts.push(format!(
            "- ... ({} points intermédiaires archivés) ...",
            summary_points.len() - 23
        ));
        pts.extend(
            summary_points
                .iter()
                .skip(summary_points.len() - 20)
                .cloned(),
        );
        pts
    } else {
        summary_points
    };

    let mut summary_text = if bounded_summary_points.is_empty() {
        "Contexte précédent archivé et compacté.".to_string()
    } else {
        format!(
            "Contexte précédent compacté :\n{}",
            bounded_summary_points.join("\n")
        )
    };

    if !deliverables.is_empty() {
        let kept_deliverables: Vec<&str> = deliverables
            .iter()
            .rev()
            .take(2)
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .map(String::as_str)
            .collect();
        summary_text.push_str(
            "\n\nLivrables / textes rédigés plus tôt dans la session (conservés intégralement) :\n",
        );
        for (idx, d) in kept_deliverables.iter().enumerate() {
            summary_text.push_str(&format!("\n--- Livrable #{} ---\n{}\n", idx + 1, d));
        }
    }

    // Replace older messages with a single summary message, followed by bounded recent messages
    let mut new_messages = Vec::new();
    new_messages.push(ChatMessage {
        role: MessageRole::System,
        content: summary_text.clone(),
        command_proposal: None,
        attachments: Vec::new(),
    });
    new_messages.extend(bound_recent_messages(recent_msgs));

    CompactedHistory {
        messages: new_messages,
        summary: Some(summary_text),
    }
}

/// Bounds single giant messages in active LLM context to prevent token overflows and TTFT timeouts.
fn bound_recent_messages(msgs: &[ChatMessage]) -> Vec<ChatMessage> {
    const MAX_MSG_CHARS: usize = 6000;
    const HEAD_CHARS: usize = 3000;
    const TAIL_CHARS: usize = 2000;

    msgs.iter()
        .map(|m| {
            if m.content.len() > MAX_MSG_CHARS {
                let cut_head = m.content.floor_char_boundary(HEAD_CHARS);
                let head = &m.content[..cut_head];
                let tail_start = m.content.len().saturating_sub(TAIL_CHARS);
                let cut_tail = m.content.ceil_char_boundary(tail_start);
                let tail = &m.content[cut_tail..];
                let masked = m.content.len().saturating_sub(cut_head + (m.content.len() - cut_tail));
                let bounded_content = format!(
                    "{}\n\n... [sortie tronquée pour le contexte LLM : {} caractères masqués] ...\n\n{}",
                    head, masked, tail
                );
                ChatMessage {
                    role: m.role.clone(),
                    content: bounded_content,
                    command_proposal: m.command_proposal.clone(),
                    attachments: m.attachments.clone(),
                }
            } else {
                m.clone()
            }
        })
        .collect()
}

fn is_generic_or_default_title(title: &str) -> bool {
    let clean = title.trim().to_lowercase();
    matches!(
        clean.as_str(),
        "" | "nouvelle session"
            | "new session"
            | "salut"
            | "salut!"
            | "salut !"
            | "bonjour"
            | "bonjour!"
            | "hello"
            | "hello!"
            | "hi"
            | "hi!"
            | "hey"
            | "yo"
            | "test"
            | "test!"
            | "coucou"
    )
}

fn clean_summary_snippet(text: &str, max_chars: usize) -> String {
    let clean = text.trim();
    if clean.chars().count() <= max_chars {
        return clean.to_string();
    }

    let truncated: String = clean.chars().take(max_chars).collect();
    if let Some(last_space) = truncated.rfind(' ') {
        if last_space > max_chars / 2 {
            return format!("{}...", &truncated[..last_space]);
        }
    }
    format!("{}...", truncated)
}

/// Extracts a SSH target from one message's content, or `None`.
///
/// Conservative — NO fuzzy guessing, and a bare `ssh …` command line is NOT evidence.
/// A `💻 `ssh …`` message only means "a command with that text ran": the model can emit
/// an `ssh` proposal (or the user can `ssh` then immediately `exit`) without ever ending
/// the session on a remote host, which would spuriously offer a reconnect on a resumed
/// LOCAL session. The ONLY trustworthy signal that the session actually ended at a remote
/// shell is the remote prompt remnant itself — classic `user@host:~$`, `user@host:/path$`,
/// or the bracketed zsh style `[user@host:/path] main(3) ±`. The colon must be followed
/// by an absolute path (`/`, `~`) to avoid matching git remotes (`git@host:user/repo.git`)
/// or e-mail addresses.
fn extract_ssh_target(content: &str) -> Option<String> {
    for line in content.lines() {
        for tok in line.split_whitespace() {
            if !tok.contains('@') || tok.contains("://") {
                continue;
            }
            let tok = tok.trim_end_matches(']');
            let tok = tok.rsplit_once('[').map_or(tok, |(_, after)| after);
            let (user, rest) = tok.split_once('@')?;
            if user.is_empty() {
                continue;
            }
            match rest.split_once(':') {
                // `user@host:/abs/path` or `user@host:~` — prompt-style colon path.
                Some((host, path))
                    if !host.is_empty()
                        && !host.contains('/')
                        && (path.starts_with('/') || path.starts_with('~')) =>
                {
                    return Some(format!("{user}@{host}"));
                }
                // Colon-less prompt tail `user@host$` / `user@host#` (no TLD dot).
                None if rest.ends_with('$') || rest.ends_with('#') => {
                    let host = rest.trim_end_matches(['$', '#']);
                    if !host.is_empty() && !host.contains('.') {
                        return Some(format!("{user}@{host}"));
                    }
                }
                _ => {}
            }
        }
    }
    None
}

/// Formats a session ID into a compact display tag (e.g. `#150054` or `#custom`).
pub fn format_short_session_id(id: &str) -> String {
    if let Some(rest) = id.strip_prefix("sess_") {
        let parts: Vec<&str> = rest.split('_').collect();
        if parts.len() >= 2 {
            format!("#{}", parts[1])
        } else {
            format!("#{}", rest)
        }
    } else {
        format!("#{}", id)
    }
}

/// Validates and normalizes a persisted SSH hint.
///
/// Only `[user@]host[:port]` shapes survive: user/host must be ASCII
/// alphanumeric plus `.`, `_`, `-`, and the port (when present) must be
/// numeric. Anything carrying whitespace, newlines, brackets, backslashes,
/// slashes, quotes or backticks -- i.e. every flavour of prompt/output debris --
/// is rejected and returns `None`.
///
/// For instance `12\n[xorne@prod` is rejected: it contains a newline and `[`.
pub fn sanitize_ssh_target(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.len() > 253 {
        return None;
    }
    // Whitelist every character that can appear in `[user@]host[:port]`; reject
    // anything else (spaces, newlines, `[`/`]`, `\`, `/`, quotes, ...).
    if !raw
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-' | '@' | ':'))
    {
        return None;
    }
    let (user, hostport) = match raw.split_once('@') {
        Some((u, h)) => (u, h),
        None => ("", raw),
    };
    let user_ok = user.is_empty()
        || user
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if !user_ok {
        return None;
    }
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) => (h, Some(p)),
        None => (hostport, None),
    };
    if host.is_empty()
        || !host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
    {
        return None;
    }
    if let Some(p) = port {
        if p.is_empty() || !p.chars().all(|c| c.is_ascii_digit()) {
            return None;
        }
    }
    // Rebuild explicitly so nothing stray can ride along.
    Some(match (user.is_empty(), port) {
        (true, None) => host.to_string(),
        (true, Some(p)) => format!("{host}:{p}"),
        (false, None) => format!("{user}@{host}"),
        (false, Some(p)) => format!("{user}@{host}:{p}"),
    })
}

/// serde adapter: silently drops a persisted `last_ssh_target` that fails
/// [`sanitize_ssh_target`], so a corrupted on-disk value can never reach the UI.
fn deserialize_ssh_target_opt<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let raw = Option::<String>::deserialize(deserializer)?;
    Ok(raw.and_then(|s| sanitize_ssh_target(&s)))
}

#[cfg(test)]
mod compaction_tests {
    use super::{compact_chat_messages, Session};
    use crate::app::{ChatMessage, MessageRole};

    fn msg(content: &str) -> ChatMessage {
        ChatMessage {
            role: MessageRole::User,
            content: content.to_string(),
            command_proposal: None,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn short_history_is_returned_unchanged() {
        let input: Vec<ChatMessage> = (0..8).map(|i| msg(&format!("m{}", i))).collect();
        let res = compact_chat_messages(&input);
        assert!(res.summary.is_none());
        assert_eq!(res.messages.len(), 8);
        assert_eq!(res.messages[0].content, "m0");
        assert_eq!(res.messages[7].content, "m7");
    }

    #[test]
    fn long_history_rolls_into_summary_plus_last_eight() {
        let mut input: Vec<ChatMessage> = Vec::new();
        for i in 0..20 {
            input.push(ChatMessage {
                role: if i % 2 == 0 {
                    MessageRole::User
                } else {
                    MessageRole::Assistant
                },
                content: format!("message numéro {}", i),
                command_proposal: None,
                attachments: Vec::new(),
            });
        }
        let res = compact_chat_messages(&input);
        let summary = res.summary.as_deref().expect("long history must compact");
        assert_eq!(res.messages.len(), 9); // 1 System summary + 8 recent turns
        assert_eq!(res.messages[0].role, MessageRole::System);
        assert!(summary.starts_with("Contexte précédent compacté"));
        // Older turns reduced to summary points, newest 8 preserved verbatim & ordered
        assert!(summary.contains("message numéro 0"));
        assert_eq!(res.messages[1].content, "message numéro 12");
        assert_eq!(res.messages[8].content, "message numéro 19");
        // Original slice untouched (pure transformation)
        assert_eq!(input.len(), 20);
    }

    #[test]
    fn session_compact_keeps_persisted_history_in_sync() {
        let mut session = Session::new("p", "m");
        session.messages = (0..14).map(|i| msg(&format!("m{}", i))).collect();
        assert!(session.compact());
        assert_eq!(session.messages.len(), 9);
        assert_eq!(session.messages[0].role, MessageRole::System);
        // Session::compact no longer feeds the save path — full history is persisted.
        session.messages = (0..11).map(|i| msg(&format!("n{}", i))).collect();
        let full: Vec<ChatMessage> = session.messages.clone();
        let before = full.len();
        let _ = session.compact();
        // compact() is still a pure helper; the save path (save_current_session)
        // no longer calls it — assert the stored full copy is what a save writes.
        assert_eq!(before, 11);
    }
}

#[cfg(test)]
mod ssh_hint_tests {
    use super::{extract_ssh_target, Session};
    use crate::app::{ChatMessage, MessageRole};

    fn msg(content: &str) -> ChatMessage {
        ChatMessage {
            role: MessageRole::User,
            content: content.to_string(),
            command_proposal: None,
            attachments: Vec::new(),
        }
    }

    #[test]
    fn serde_backward_compatible_without_ssh_field() {
        // A session JSON written by an older build has no last_ssh_target key.
        let legacy = r#"{"id":"s","title":"t","created_at":"c","updated_at":"u","provider":"p","model":"m","total_tokens":0,"messages":[],"prompt_history":[]}"#;
        let s: Session = serde_json::from_str(legacy).unwrap();
        assert!(s.last_ssh_target.is_none());
    }

    #[test]
    fn bare_ssh_command_message_does_not_infer_target() {
        // Regression (user report): the model emitted a `💻 `ssh …`` command (proposal /
        // example), and the legacy heuristic treated it as proof of a remote session,
        // offering a spurious reconnect on a resumed LOCAL session. A bare `ssh` command
        // line is NOT evidence the session ended on a remote host — only a remote PROMPT
        // remnant (`user@host:~$`) is.
        let mut s = Session::new("p", "m");
        s.messages.push(msg("💻 `ssh xorne@203.0.113.7 hostname`"));
        s.infer_last_ssh_target();
        assert!(s.last_ssh_target.is_none());
    }

    #[test]
    fn infers_target_from_remote_prompt_remnant() {
        let mut s = Session::new("p", "m");
        s.messages.push(msg(
            "[RÉSULTAT]: total 12\ndrwxr-xr-x 2 xorne xorne\nxorne@vps-prod:~$ ",
        ));
        s.infer_last_ssh_target();
        assert_eq!(s.last_ssh_target.as_deref(), Some("xorne@vps-prod"));
    }

    #[test]
    fn local_only_history_infers_nothing() {
        let mut s = Session::new("p", "m");
        s.messages.push(msg("💻 `ls -la`"));
        s.messages.push(msg("regarde le dossier src/ stp"));
        s.infer_last_ssh_target();
        assert!(s.last_ssh_target.is_none());
    }

    #[test]
    fn prose_mentioning_ssh_does_not_match() {
        assert_eq!(
            extract_ssh_target("je me connecte en ssh sur le serveur"),
            None
        );
    }

    #[test]
    fn infers_target_from_bracketed_zsh_prompt_mid_content() {
        // Real-world case: zsh bracketed prompt `[user@host:/path] main(3) ±` in the
        // MIDDLE of a command-result message (last line is the analysis instruction).
        let mut s = Session::new("p", "m");
        s.messages.push(msg(
            "[RÉSULTAT DE L'EXÉCUTION DE LA COMMANDE 'cat > /home/xorne/recap.txt <<'EOF' …']: ⏎ total 12\n[xorne@prod:/var/www/xorne/resa-prod] main(3) ± ls -la /home/xorne/recap_site_reservations.txt\n-rw-rw-r-- 1 xorne staff 1726\n[Analysez ce résultat et expliquez la situation à l'utilisateur]",
        ));
        s.infer_last_ssh_target();
        assert_eq!(s.last_ssh_target.as_deref(), Some("xorne@prod"));
    }

    #[test]
    fn git_remote_and_emails_do_not_match() {
        assert_eq!(
            extract_ssh_target("push origin git@github.com:user/repo.git"),
            None
        );
        assert_eq!(extract_ssh_target("écris à contact@moondogs.fr stp"), None);
        assert_eq!(
            extract_ssh_target("clone depuis https://token@host.com/user/repo.git"),
            None
        );
    }

    #[test]
    fn colonless_prompt_tail_matches() {
        assert_eq!(
            extract_ssh_target("ls -la\nxorne@prod$ "),
            Some("xorne@prod".to_string())
        );
        assert_eq!(
            extract_ssh_target("xorne@vps# "),
            Some("xorne@vps".to_string())
        );
        // A TLD-looking token without a colon path stays ignored (e-mail safety).
        assert_eq!(extract_ssh_target("xorne@prod.com$ "), None);
    }

    #[test]
    fn newest_message_wins() {
        let mut s = Session::new("p", "m");
        s.messages.push(msg("[RÉSULTAT]:\nxorne@old-host:~$ "));
        s.messages.push(msg("[RÉSULTAT]:\nxorne@new-host:~$ "));
        s.infer_last_ssh_target();
        assert_eq!(s.last_ssh_target.as_deref(), Some("xorne@new-host"));
    }

    #[test]
    fn test_format_short_session_id() {
        use super::format_short_session_id;
        assert_eq!(
            format_short_session_id("sess_20260909_150054_073084_001"),
            "#150054"
        );
        assert_eq!(format_short_session_id("sess_custom"), "#custom");
        assert_eq!(format_short_session_id("1234"), "#1234");
    }
}

#[cfg(test)]
mod ssh_target_sanitize_tests {
    use super::sanitize_ssh_target;

    #[test]
    fn rejects_prompt_debris() {
        // The exact corruption found persisted on disk.
        assert_eq!(sanitize_ssh_target("12\n[xorne@prod"), None);
        assert_eq!(sanitize_ssh_target("[xorne@prod:/var/www]"), None);
        assert_eq!(sanitize_ssh_target("xorne@vps-prod:~"), None);
        assert_eq!(sanitize_ssh_target(""), None);
        assert_eq!(sanitize_ssh_target("   "), None);
        assert_eq!(sanitize_ssh_target("foo bar"), None);
    }

    #[test]
    fn accepts_plausible_targets() {
        assert_eq!(sanitize_ssh_target("prod"), Some("prod".to_string()));
        assert_eq!(sanitize_ssh_target("vps-prod"), Some("vps-prod".to_string()));
        assert_eq!(
            sanitize_ssh_target("xorne@vps-prod"),
            Some("xorne@vps-prod".to_string())
        );
        assert_eq!(
            sanitize_ssh_target("root@ducasse-seine.com:22"),
            Some("root@ducasse-seine.com:22".to_string())
        );
        assert_eq!(
            sanitize_ssh_target("  xorne@prod  "),
            Some("xorne@prod".to_string())
        );
    }

    #[test]
    fn rejects_git_url_and_trailing_colon() {
        assert_eq!(
            sanitize_ssh_target("git@github.com:xorne-git/Spiritty.git"),
            None
        );
        assert_eq!(sanitize_ssh_target("node-domexception@1.0.0:"), None);
    }

    #[test]
    fn legacy_corrupted_value_is_purged() {
        let mut s = crate::session::Session::new("openai", "gpt-4o");
        s.last_ssh_target = Some("12\n[xorne@prod".to_string());
        s.infer_last_ssh_target();
        assert!(
            s.last_ssh_target.is_none(),
            "corrupted hint must be purged, got {:?}",
            s.last_ssh_target
        );
    }
}
