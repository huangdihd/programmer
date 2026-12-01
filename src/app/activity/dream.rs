// Copyright (C) 2026 huangdihd
// SPDX-License-Identifier: GPL-3.0-or-later

//! Pure, presentation-only interpretations of Dream audit records.
use super::*;
use crate::memory::dream::DreamAction;
use ratatui::text::Span;

#[derive(Debug, PartialEq, Eq)]
pub(super) struct FailureReason {
    pub short: String,
    pub explanation: String,
    pub upstream: Option<String>,
}

pub(super) fn failure_reason(
    status: DreamRunStatus,
    error: Option<&str>,
    timeout: Option<u64>,
) -> FailureReason {
    let reason = |short: &str, explanation: &str| FailureReason {
        short: short.into(),
        explanation: explanation.into(),
        upstream: None,
    };
    if status == DreamRunStatus::Interrupted {
        return reason(
            "App closed before the plan finished",
            "App closed before the plan finished.",
        );
    }
    let text = error.unwrap_or("");
    let lower = text.to_ascii_lowercase();
    let structured = text
        .char_indices()
        .filter(|(_, character)| *character == '{')
        .find_map(|(index, _)| {
            serde_json::Deserializer::from_str(&text[index..])
                .into_iter::<serde_json::Value>()
                .next()
                .and_then(Result::ok)
        });
    let code = structured
        .as_ref()
        .and_then(|value| value.get("statusCode"))
        .and_then(|value| value.as_u64().or_else(|| value.as_str()?.parse().ok()));
    if code == Some(429) || lower.contains("429") || lower.contains("rate limit") {
        let data = structured.as_ref().and_then(|value| value.get("data"));
        let source = data
            .and_then(|value| value.get("source"))
            .and_then(|value| value.as_str())
            .unwrap_or("The server");
        let upstream = data
            .and_then(|value| value.pointer("/error/message"))
            .and_then(|value| value.as_str())
            .map(str::to_owned);
        let error_code = data
            .and_then(|value| value.pointer("/error/code"))
            .map(|value| {
                value
                    .as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| value.to_string())
            });
        let suffix = error_code
            .map(|value| format!(", code {value}"))
            .unwrap_or_default();
        return FailureReason {
            short: "Rate limited (429)".into(),
            explanation: format!(
                "{source} rejected the request: rate limit reached (HTTP 429{suffix})."
            ),
            upstream,
        };
    }
    if lower.contains("timeout") || lower.contains("timed out") {
        let recorded_timeout = text
            .split_whitespace()
            .collect::<Vec<_>>()
            .windows(2)
            .find_map(|words| {
                (words[1] == "s" || words[1].starts_with("second"))
                    .then(|| words[0].parse::<u64>().ok())
                    .flatten()
            });
        let short = timeout
            .or(recorded_timeout)
            .map(|seconds| format!("Timed out after {seconds} s"))
            .unwrap_or_else(|| "Timed out".into());
        return FailureReason {
            explanation: format!("{short}; the server did not finish the request in time."),
            short,
            upstream: None,
        };
    }
    if [
        "failed to lookup address information",
        "connection refused",
        "network unreachable",
        "connect error",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
    {
        return reason(
            "Network unreachable",
            "The server address could not be resolved.",
        );
    }
    if [
        "peer closed connection without sending tls close_notify",
        "connection reset",
        "connection closed",
        "unexpected eof",
    ]
    .iter()
    .any(|pattern| lower.contains(pattern))
    {
        return reason(
            "Connection closed by server",
            "The server closed the secure connection before the response completed.",
        );
    }
    if lower.contains("returned no text")
        || lower.contains("no text")
        || lower.contains("incomplete")
    {
        return reason(
            "Model returned no text",
            "The model returned no usable text for a Dream plan.",
        );
    }
    if lower.contains("invalid dream plan") {
        return reason(
            "Model returned an invalid plan",
            "The model's plan could not be parsed; no memories were changed.",
        );
    }
    // Gateways often report a bare status line such as `502 Bad Gateway`.
    let status_line = [
        (500, "internal server error"),
        (502, "bad gateway"),
        (503, "service unavailable"),
        (504, "gateway timeout"),
    ]
    .into_iter()
    .find_map(|(code, phrase)| lower.contains(&format!("{code} {phrase}")).then_some(code));
    let http_code = code.or(status_line).or_else(|| {
        lower
            .split(|character: char| !character.is_ascii_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .windows(2)
            .find_map(|words| {
                if matches!(words[0], "http" | "status" | "statuscode") {
                    words[1]
                        .parse::<u64>()
                        .ok()
                        .filter(|value| (100..600).contains(value))
                } else {
                    None
                }
            })
    });
    if let Some(code) = http_code {
        let label = if code >= 500 {
            "Server error"
        } else {
            "HTTP error"
        };
        return FailureReason {
            short: format!("{label} ({code})"),
            explanation: format!("The server could not complete the request (HTTP {code})."),
            upstream: None,
        };
    }
    let short = crate::session::truncate_first_line(
        text.lines()
            .find(|line| !line.trim().is_empty())
            .unwrap_or("No failure details recorded"),
        48,
    );
    FailureReason {
        explanation: short.clone(),
        short,
        upstream: None,
    }
}

pub(super) fn status(record: &DreamHistory) -> (&'static str, DreamStatusTone) {
    match record.status {
        DreamRunStatus::Generating => ("Running", DreamStatusTone::Running),
        DreamRunStatus::Preview => ("Preview", DreamStatusTone::Preview),
        DreamRunStatus::Applied if record.rollback_run_id.is_some() => {
            ("Undone", DreamStatusTone::Neutral)
        }
        DreamRunStatus::Applied => ("Applied", DreamStatusTone::Applied),
        DreamRunStatus::RolledBack => ("Undo", DreamStatusTone::Neutral),
        DreamRunStatus::Incomplete => ("Partly applied", DreamStatusTone::Warning),
        DreamRunStatus::Interrupted => ("Interrupted", DreamStatusTone::Warning),
        DreamRunStatus::ApplyFailed | DreamRunStatus::GenerationFailed => {
            ("Failed", DreamStatusTone::Failed)
        }
    }
}

pub(super) fn failure_key(record: &DreamHistory) -> Option<(&'static str, String)> {
    let category = match record.status {
        DreamRunStatus::GenerationFailed | DreamRunStatus::ApplyFailed => "Failed",
        DreamRunStatus::Interrupted => "Interrupted",
        _ => return None,
    };
    Some((
        category,
        failure_reason(record.status, record.error.as_deref(), None).short,
    ))
}

pub(super) fn groups(records: &[DreamHistory]) -> Vec<Vec<&DreamHistory>> {
    let mut groups: Vec<Vec<&DreamHistory>> = Vec::new();
    for record in records {
        let key = failure_key(record);
        if key.is_some()
            && groups
                .last()
                .is_some_and(|group| failure_key(group[0]) == key)
        {
            groups.last_mut().expect("existing group").push(record);
        } else {
            groups.push(vec![record]);
        }
    }
    groups
}

pub(super) fn search_text(record: &DreamHistory) -> String {
    let mut fields = vec![record.run_id.clone(), status(record).0.into()];
    if failure_key(record).is_some() || record.status == DreamRunStatus::Incomplete {
        let reason = failure_reason(record.status, record.error.as_deref(), None);
        fields.extend([reason.short, reason.explanation]);
        fields.extend(reason.upstream);
    }
    fields.extend(
        record
            .before
            .iter()
            .chain(&record.after)
            .map(|entry| entry.name.clone()),
    );
    if let Some(plan) = &record.plan {
        fields.extend(
            plan.operations
                .iter()
                .filter_map(|operation| operation.name.clone()),
        );
    }
    fields.join("\n")
}

pub(super) fn queued_source_sessions(
    group: &[&DreamHistory],
    pending: &[crate::memory::dream::PendingDream],
) -> usize {
    group
        .iter()
        .flat_map(|attempt| &attempt.sources)
        .filter(|source| pending.iter().any(|queued| queued.id == source.id))
        .map(|source| &source.session_id)
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

pub(super) fn recent_failures(
    records: &[DreamHistory],
    queued_sessions: Option<usize>,
) -> Option<String> {
    let failures: Vec<_> = records
        .iter()
        .take_while(|record| failure_key(record).is_some())
        .collect();
    if failures.len() < 2 {
        return None;
    }
    // Newest reasons first, at most three, so the one-row notice stays readable.
    let mut reasons: Vec<String> = Vec::new();
    for record in &failures {
        let short = failure_reason(record.status, record.error.as_deref(), None).short;
        if !reasons.contains(&short) {
            reasons.push(short);
        }
    }
    let shown = reasons.len().min(3);
    let mut reason_text = reasons[..shown].join(", ");
    if reasons.len() > shown {
        reason_text.push_str(", …");
    }
    Some(format!(
        "Last {} runs failed ({reason_text}). {}",
        failures.len(),
        queued_sessions
            .map(|count| format!("{count} sessions are still queued."))
            .unwrap_or_else(|| "Queue status unavailable.".into())
    ))
}

pub(super) fn rollback_details(
    record: &DreamHistory,
    preview_run_id: &str,
    affected: &[String],
    conflicts: &[String],
) -> Result<String, String> {
    if preview_run_id != record.run_id {
        return Err("Undo preview does not match the selected run.".into());
    }
    if !conflicts.is_empty() {
        let titles = conflicts
            .iter()
            .map(|id| {
                record
                    .after
                    .iter()
                    .chain(&record.before)
                    .find(|entry| &entry.id == id)
                    .map(|entry| entry.name.as_str())
                    .unwrap_or(id)
            })
            .collect::<Vec<_>>();
        return Err(format!(
            "Not touched (changed since): {}. Undo blocked; no memories will be changed.",
            titles.join(", ")
        ));
    }
    let mut changes = Vec::new();
    for id in affected {
        let before = record.before.iter().find(|entry| &entry.id == id);
        let after = record.after.iter().find(|entry| &entry.id == id);
        let action = match (before, after) {
            (None, _) => "Remove",
            (Some(_), None) => "Restore",
            (Some(old), Some(new)) if old.status != new.status => "Restore",
            _ => "Revert",
        };
        let title = before
            .or(after)
            .map(|entry| entry.name.as_str())
            .unwrap_or(id);
        changes.push(format!("{action} · {title}"));
    }
    Ok(format!(
        "These memories go back to how they were before {}:\n\n{}\n\nSource sessions will not be requeued. Conflicts block the whole undo.",
        relative_time_label(record.created_at),
        changes.join("\n")
    ))
}

pub(super) fn changes(record: &DreamHistory) -> (String, Vec<Line<'static>>) {
    let mut lines = Vec::new();
    let mut counts = [0usize; 4];
    let mut merged_count = 0usize;
    let preview = record.status == DreamRunStatus::Preview;
    let mut consumed = std::collections::BTreeSet::new();
    // Only explicit replacement links establish merge provenance. Mere adjacency
    // of archive and create operations is not evidence that they were a merge.
    if let Some(plan) = &record.plan {
        for operation in &plan.operations {
            let Some(source_id) = &operation.supersedes else {
                continue;
            };
            let replacement = record
                .after
                .iter()
                .find(|entry| entry.supersedes.as_ref() == Some(source_id));
            if !preview && replacement.is_none() {
                continue;
            }
            let mut source_ids = vec![source_id.clone()];
            for related in operation.related_memories.iter().flatten() {
                let retired = record.before.iter().any(|entry| {
                    &entry.id == related && entry.status == crate::memory::MemoryStatus::Active
                }) && record.after.iter().any(|entry| {
                    &entry.id == related && entry.status != crate::memory::MemoryStatus::Active
                });
                let proposed_retirement = plan.operations.iter().any(|candidate| {
                    candidate.id.as_ref() == Some(related)
                        && matches!(
                            candidate.action,
                            DreamAction::Archive | DreamAction::Supersede
                        )
                });
                if retired || preview && proposed_retirement {
                    source_ids.push(related.clone());
                }
            }
            source_ids.sort();
            source_ids.dedup();
            let title = replacement
                .map(|entry| entry.name.as_str())
                .or(operation.name.as_deref())
                .unwrap_or("Replacement memory");
            let source_titles: Vec<_> = source_ids
                .iter()
                .map(|id| {
                    record
                        .before
                        .iter()
                        .find(|entry| &entry.id == id)
                        .map(|entry| entry.name.as_str())
                        .unwrap_or(id)
                })
                .collect();
            lines.push(change_line(
                "Merged",
                palette::PURPLE,
                &format!("{} → 1", source_ids.len()),
                title,
                false,
            ));
            for source in &source_titles {
                lines.push(Line::from(vec![
                    Span::raw(" ".repeat(CHANGE_LABEL_WIDTH + CHANGE_KIND_WIDTH)),
                    Span::styled(format!("└ {source}"), Style::default().fg(palette::FAINT)),
                ]));
            }
            merged_count += source_ids.len();
            consumed.extend(source_ids);
            if let Some(entry) = replacement {
                consumed.insert(entry.id.clone());
            }
            counts[2] += 1;
        }
        if preview {
            for operation in &plan.operations {
                if operation.supersedes.is_some()
                    || operation
                        .id
                        .as_ref()
                        .is_some_and(|id| consumed.contains(id))
                {
                    continue;
                }
                let (index, label) = match operation.action {
                    DreamAction::Create => (0, "New"),
                    DreamAction::Update => (1, "Updated"),
                    DreamAction::Archive | DreamAction::Supersede => (3, "Archived"),
                };
                counts[index] += 1;
                let title = operation
                    .name
                    .as_deref()
                    .or(operation.id.as_deref())
                    .unwrap_or("Untitled memory");
                lines.push(change_line(
                    label,
                    change_color(index),
                    operation.kind.map(kind_label).unwrap_or_default(),
                    title,
                    operation.scope == Some(crate::memory::MemoryScope::Global),
                ));
            }
        }
    }
    if !preview {
        let mut identifiers: Vec<_> = record
            .before
            .iter()
            .chain(&record.after)
            .map(|entry| &entry.id)
            .collect();
        identifiers.sort();
        identifiers.dedup();
        for id in identifiers {
            if consumed.contains(id) {
                continue;
            }
            let before = record.before.iter().find(|entry| &entry.id == id);
            let after = record.after.iter().find(|entry| &entry.id == id);
            if serde_json::to_value(before).expect("serializable memory")
                == serde_json::to_value(after).expect("serializable memory")
            {
                continue;
            }
            let (index, label) = match (before, after) {
                (None, Some(_)) => (0, "New"),
                (_, Some(entry)) if entry.status != crate::memory::MemoryStatus::Active => {
                    (3, "Archived")
                }
                (Some(_), None) => (3, "Archived"),
                _ => (1, "Updated"),
            };
            counts[index] += 1;
            let title = after
                .or(before)
                .map(|entry| entry.name.as_str())
                .unwrap_or(id);
            let entry = after.or(before);
            lines.push(change_line(
                label,
                change_color(index),
                entry
                    .map(|entry| kind_label(entry.kind))
                    .unwrap_or_default(),
                title,
                entry.is_some_and(|entry| entry.scope == crate::memory::MemoryScope::Global),
            ));
        }
    }
    let mut summary = Vec::new();
    if counts[0] > 0 {
        summary.push(format!("+{} new", counts[0]));
    }
    if counts[1] > 0 {
        summary.push(format!("{} updated", counts[1]));
    }
    if counts[2] > 0 {
        summary.push(format!("{merged_count} merged into {}", counts[2]));
    }
    if counts[3] > 0 {
        summary.push(format!("{} archived", counts[3]));
    }
    if summary.is_empty() {
        summary.push(
            if preview {
                "No proposed changes"
            } else {
                "No recorded memory changes"
            }
            .into(),
        );
    }
    (summary.join(" · "), lines)
}

const CHANGE_LABEL_WIDTH: usize = 10;
const CHANGE_KIND_WIDTH: usize = 12;

/// One aligned change row: coloured action, faint kind, then the memory title.
fn change_line(label: &str, color: Color, kind: &str, title: &str, global: bool) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            format!("{label:<CHANGE_LABEL_WIDTH$}"),
            Style::default().fg(color),
        ),
        Span::styled(
            format!("{kind:<CHANGE_KIND_WIDTH$}"),
            Style::default().fg(palette::FAINT),
        ),
        Span::styled(
            readable_title(title, kind).to_owned(),
            Style::default().fg(palette::TEXT),
        ),
    ];
    if global {
        spans.push(Span::styled(
            " · global",
            Style::default().fg(palette::FAINT),
        ));
    }
    Line::from(spans)
}

/// Memory names are slugs that often repeat their kind (`project-fact-…`);
/// the kind already has its own column, so drop that prefix.
fn readable_title<'a>(title: &'a str, kind: &str) -> &'a str {
    let prefix = match kind {
        "fact" => "project-fact-".to_owned(),
        "issue" => "known-issue-".to_owned(),
        other => format!("{other}-"),
    };
    title
        .strip_prefix(prefix.as_str())
        .filter(|rest| !rest.is_empty())
        .unwrap_or(title)
}

fn kind_label(kind: crate::memory::MemoryKind) -> &'static str {
    use crate::memory::MemoryKind;
    match kind {
        MemoryKind::Preference => "preference",
        MemoryKind::ProjectFact => "fact",
        MemoryKind::Decision => "decision",
        MemoryKind::Convention => "convention",
        MemoryKind::Workflow => "workflow",
        MemoryKind::Constraint => "constraint",
        MemoryKind::KnownIssue => "issue",
    }
}

fn change_color(index: usize) -> Color {
    match index {
        0 => palette::GREEN,
        1 => palette::BLUE,
        2 => palette::PURPLE,
        _ => palette::MUTED,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn nested_provider_error_extracts_the_actual_upstream_reason() {
        let error = r#"failed to deserialize api response: error:invalid type: boolean `true`, expected struct ApiError at line 2 column 15 content:{
  "error": true,
  "url": "https://hub.shouldbe.top/api/openai/responses",
  "statusCode": 429,
  "statusMessage": "Server Error",
  "message": "",
  "data": {
    "error": {
      "message": "您的账户已达到速率限制，请您控制请求频率",
      "type": "provider_error",
      "code": "1302"
    },
    "source": "glm-coding-plan"
  }
}"#;
        let reason = failure_reason(DreamRunStatus::GenerationFailed, Some(error), None);
        assert_eq!(reason.short, "Rate limited (429)");
        assert_eq!(
            reason.explanation,
            "glm-coding-plan rejected the request: rate limit reached (HTTP 429, code 1302)."
        );
        assert_eq!(
            reason.upstream.as_deref(),
            Some("您的账户已达到速率限制，请您控制请求频率")
        );
        assert!(!reason.explanation.contains("https://"));
    }

    #[test]
    fn failure_reasons_classify_real_transport_errors() {
        for (text, short) in [
            (
                r#"API error: {"statusCode":429,"data":{"source":"gateway","error":{"message":"quota exhausted","code":"quota"}}}"#,
                "Rate limited (429)",
            ),
            ("HTTP client timeout", "Timed out"),
            (
                "HTTP client timeout after 60 seconds",
                "Timed out after 60 s",
            ),
            (
                "failed to lookup address information: nodename nor servname provided",
                "Network unreachable",
            ),
            (
                "peer closed connection without sending TLS close_notify",
                "Connection closed by server",
            ),
            (
                "Dream model returned no text (incomplete)",
                "Model returned no text",
            ),
            ("HTTP 500 Internal Server Error", "Server error (500)"),
            ("HTTP 503 Service Unavailable", "Server error (503)"),
            ("HTTP 502 Bad Gateway", "Server error (502)"),
            ("HTTP 401 Unauthorized", "HTTP error (401)"),
            (
                "Dream response incomplete: token budget exhausted",
                "Model returned no text",
            ),
            ("Unknown failure\nprivate details", "Unknown failure"),
        ] {
            assert_eq!(
                failure_reason(DreamRunStatus::GenerationFailed, Some(text), None).short,
                short
            );
        }
        let reason = failure_reason(
            DreamRunStatus::GenerationFailed,
            Some(
                r#"{"statusCode":429,"data":{"source":"gateway","error":{"message":"quota exhausted","code":"quota"}}}"#,
            ),
            None,
        );
        assert_eq!(
            reason.explanation,
            "gateway rejected the request: rate limit reached (HTTP 429, code quota)."
        );
        assert_eq!(reason.upstream.as_deref(), Some("quota exhausted"));
        assert_eq!(
            failure_reason(DreamRunStatus::Interrupted, None, None).explanation,
            "App closed before the plan finished."
        );
    }
}
