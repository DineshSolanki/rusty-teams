use std::ops::Range;

use chrono::{DateTime, Utc};
use rusqlite::{Connection, OptionalExtension, Row, Transaction, params};

use crate::error::Result;
use crate::models::{ConversationHit, MessageRecord, SearchHit, resolved_name};
use crate::sidebar::folded_name;
use crate::store::{Store, json_ids};
use crate::text::plain_text;
use crate::time::{from_millis, to_millis};

const SNIPPET_TOKENS: i64 = 12;
const SENDER_FILTER: &str = "from:";
// Removed conversations keep their cached history, but must not take a slot in the result limit.
const LISTED_CONVERSATION: &str = "(k.conversation_id IN (SELECT id FROM chats)
    OR k.conversation_id IN (SELECT id FROM channels))";

// bm25 is lower for a better match. The text counts more than the sender, and a message of today
// three times as much as a very old one, two times after a month.
const BEST_AND_RECENT_FIRST: &str = "bm25(message_search, 1.0, 0.3)
    * (1.0 + 2.0 / (1.0 + max(0, ?3 - m.created_at) / (30 * 86400000.0)))";
const LANGUAGE_SIGNS: [char; 2] = ['#', '+'];
/// More than the two lines a result shows.
const PREVIEW_CHARACTERS: i64 = 400;
const FIRST_CJK_CHARACTER: char = '\u{2e80}';

pub const HIGHLIGHT_START: char = '\u{1}';
pub const HIGHLIGHT_END: char = '\u{2}';

pub(crate) fn index_message(
    connection: &Connection,
    message: &MessageRecord,
    body: &str,
) -> Result<()> {
    let existing: Option<i64> = connection
        .prepare_cached(
            "SELECT id FROM search_keys WHERE conversation_id = ?1 AND message_id = ?2",
        )?
        .query_row(
            params![message.conversation_id, message.message_id],
            |row| row.get(0),
        )
        .optional()?;
    if body.is_empty() {
        if let Some(id) = existing {
            connection
                .prepare_cached("DELETE FROM message_search WHERE rowid = ?1")?
                .execute([id])?;
            connection
                .prepare_cached("DELETE FROM search_keys WHERE id = ?1")?
                .execute([id])?;
        }
        return Ok(());
    }
    let sender = message.sender_name.as_deref().unwrap_or_default();
    let id = match existing {
        Some(id) => {
            let current: Option<(String, String)> = connection
                .prepare_cached("SELECT body, sender FROM message_search WHERE rowid = ?1")?
                .query_row([id], |row| Ok((row.get(0)?, row.get(1)?)))
                .optional()?;
            if current
                .as_ref()
                .is_some_and(|(indexed_body, indexed_sender)| {
                    indexed_body == body && indexed_sender == sender
                })
            {
                return Ok(());
            }
            connection
                .prepare_cached("DELETE FROM message_search WHERE rowid = ?1")?
                .execute([id])?;
            id
        }
        None => {
            connection
                .prepare_cached(
                    "INSERT INTO search_keys (conversation_id, message_id) VALUES (?1, ?2)",
                )?
                .execute(params![message.conversation_id, message.message_id])?;
            connection.last_insert_rowid()
        }
    };
    connection
        .prepare_cached("INSERT INTO message_search (rowid, body, sender) VALUES (?1, ?2, ?3)")?
        .execute(params![id, body, sender])?;
    Ok(())
}

pub(crate) fn backfill(transaction: &Transaction<'_>) -> Result<()> {
    let mut statement = transaction.prepare(
        "SELECT conversation_id, message_id, sender_name, body_html FROM messages WHERE deleted = 0",
    )?;
    let rows = statement
        .query_map([], |row| {
            Ok(MessageRecord {
                conversation_id: row.get(0)?,
                message_id: row.get(1)?,
                sender_name: row.get(2)?,
                body_html: row.get(3)?,
                ..MessageRecord::default()
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for message in &rows {
        let body = plain_text(&message.body_html);
        index_message(transaction, message, &body)?;
    }
    Ok(())
}

/// Prefix-AND query. `from:name` filters on the sender. `None` when nothing searchable is left.
fn match_expression(query: &str) -> Option<String> {
    let terms: Vec<String> = query
        .split_whitespace()
        .filter_map(|word| {
            let (column, text) = match word.strip_prefix(SENDER_FILTER) {
                Some(rest) => ("sender : ", rest),
                None => ("", word),
            };
            let prefix = if language_name(text).is_some() {
                ""
            } else {
                "*"
            };
            text.chars()
                .any(char::is_alphanumeric)
                .then(|| format!("{column}\"{}\"{prefix}", text.replace('"', "\"\"")))
        })
        .collect();
    (!terms.is_empty()).then(|| terms.join(" "))
}

/// As a prefix, one letter matches almost every message. One CJK character is a word.
fn is_single_letter(word: &str) -> bool {
    let folded = folded_name(word);
    let mut letters = folded.chars().filter(|letter| letter.is_alphanumeric());
    let first = letters.next();
    letters.next().is_none()
        && first.is_some_and(|letter| letter.is_alphabetic() && !is_cjk(letter))
}

/// "c#" or "c++". The index leaves out the signs, so as a prefix it would match every C word.
fn language_name(word: &str) -> Option<&str> {
    let is_around = |sign: char| !sign.is_alphanumeric() && !LANGUAGE_SIGNS.contains(&sign);
    let name = word.trim_matches(is_around);
    (is_single_letter(name) && name.ends_with(LANGUAGE_SIGNS)).then_some(name)
}

fn language_names(query: &str) -> Vec<String> {
    query
        .split_whitespace()
        .filter_map(language_name)
        .map(str::to_lowercase)
        .collect()
}

/// A Chinese, Japanese or Korean character, which can be a word of its own.
pub fn is_cjk(character: char) -> bool {
    character.is_alphabetic() && character >= FIRST_CJK_CHARACTER
}

fn without_single_letters(query: &str) -> String {
    let words: Vec<&str> = query
        .split_whitespace()
        .filter(|word| !is_single_letter(word) || language_name(word).is_some())
        .collect();
    words.join(" ")
}

/// The cross joins keep the order of the tables, so the index on the sender gives the newest first.
fn newest_from_sender() -> String {
    format!(
        "SELECT m.conversation_id, m.message_id, m.sender_name, m.created_at,
                substr(message_search.body, 1, ?3), m.sender_id
         FROM messages m
         CROSS JOIN search_keys k ON k.conversation_id = m.conversation_id AND k.message_id = m.message_id
         CROSS JOIN message_search ON message_search.rowid = k.id
         WHERE m.sender_id = ?1 AND {LISTED_CONVERSATION}
           AND m.created_at >= ?4 AND m.created_at < ?5
         ORDER BY m.created_at DESC LIMIT ?2"
    )
}

fn search_hit(row: &Row<'_>) -> rusqlite::Result<SearchHit> {
    Ok(SearchHit {
        conversation_id: row.get(0)?,
        message_id: row.get(1)?,
        sender_name: resolved_name(row.get(2)?),
        created_at: from_millis(row.get(3)?),
        snippet: row.get(4)?,
        sender_id: row.get(5)?,
    })
}

/// Who wrote the messages of a search and when. The default is everyone, at any time.
#[derive(Debug, Clone, Default)]
pub struct MessageScope<'a> {
    pub user_id: Option<&'a str>,
    pub sent: Option<Range<DateTime<Utc>>>,
}

fn millis(sent: Option<Range<DateTime<Utc>>>) -> (Option<i64>, Option<i64>) {
    let from = sent.as_ref().map(|sent| to_millis(sent.start));
    (from, sent.map(|sent| to_millis(sent.end)))
}

impl Store {
    /// Best match first, with newer messages ahead of older ones. Snippets as in `search_messages`.
    pub fn best_messages(&self, query: &str, limit: usize) -> Result<Vec<SearchHit>> {
        self.best_messages_within(query, MessageScope::default(), limit)
    }

    /// Like `best_messages`, only those in `scope` before the limit applies.
    pub fn best_messages_within(
        &self,
        query: &str,
        scope: MessageScope<'_>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let Some(expression) = match_expression(&without_single_letters(query)) else {
            return Ok(Vec::new());
        };
        let connection = self.read()?;
        let mut statement = connection.prepare_cached(&format!(
            "WITH best AS MATERIALIZED (
                 SELECT k.id AS id, {BEST_AND_RECENT_FIRST} AS score
                 FROM message_search
                 JOIN search_keys k ON k.id = message_search.rowid
                 JOIN messages m ON m.conversation_id = k.conversation_id AND m.message_id = k.message_id
                 WHERE message_search MATCH ?1 AND {LISTED_CONVERSATION}
                   AND (?5 IS NULL OR m.sender_id = ?5)
                   AND (?6 IS NULL OR m.created_at >= ?6 AND m.created_at < ?7)
                   AND NOT EXISTS (
                       SELECT 1 FROM json_each(?4)
                       WHERE instr(lower(message_search.body), value) = 0)
                 ORDER BY score, m.created_at DESC LIMIT ?2)
             SELECT k.conversation_id, k.message_id, m.sender_name, m.created_at,
                    snippet(message_search, 0, char({}), char({}), '...', {SNIPPET_TOKENS}), m.sender_id
             FROM message_search
             JOIN best ON best.id = message_search.rowid
             JOIN search_keys k ON k.id = message_search.rowid
             JOIN messages m ON m.conversation_id = k.conversation_id AND m.message_id = k.message_id
             WHERE message_search MATCH ?1 AND message_search.rowid IN (SELECT id FROM best)
             ORDER BY best.score, m.created_at DESC",
            HIGHLIGHT_START as u32, HIGHLIGHT_END as u32
        ))?;
        let now = Utc::now().timestamp_millis();
        let (from, before) = millis(scope.sent);
        let hits = statement
            .query_map(
                params![
                    expression,
                    limit as i64,
                    now,
                    json_ids(&language_names(query)),
                    scope.user_id,
                    from,
                    before
                ],
                search_hit,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }

    /// What one person wrote in all conversations, newest first. The snippet is the start of the text.
    pub fn messages_from(
        &self,
        user_id: &str,
        sent: Option<Range<DateTime<Utc>>>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let connection = self.read()?;
        let mut statement = connection.prepare_cached(&newest_from_sender())?;
        let (from, before) = millis(sent);
        let hits = statement
            .query_map(
                params![
                    user_id,
                    limit as i64,
                    PREVIEW_CHARACTERS,
                    from.unwrap_or(i64::MIN),
                    before.unwrap_or(i64::MAX)
                ],
                search_hit,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }

    /// Newest first. Snippets wrap matches in `HIGHLIGHT_START` and `HIGHLIGHT_END`.
    pub fn search_messages(
        &self,
        query: &str,
        conversation_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        self.search_messages_sent(query, conversation_id, None, limit)
    }

    /// Like `search_messages`, only those `sent` in this time before the limit applies.
    pub fn search_messages_sent(
        &self,
        query: &str,
        conversation_id: Option<&str>,
        sent: Option<Range<DateTime<Utc>>>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let Some(expression) = match_expression(query) else {
            return Ok(Vec::new());
        };
        let connection = self.read()?;
        let mut statement = connection.prepare_cached(&format!(
            "SELECT k.conversation_id, k.message_id, m.sender_name, m.created_at,
                    snippet(message_search, 0, char({}), char({}), '...', {SNIPPET_TOKENS}), m.sender_id
             FROM message_search
             JOIN search_keys k ON k.id = message_search.rowid
             JOIN messages m ON m.conversation_id = k.conversation_id AND m.message_id = k.message_id
             WHERE message_search MATCH ?1
               AND message_search.rowid IN (
                   SELECT k.id FROM message_search
                   JOIN search_keys k ON k.id = message_search.rowid
                   JOIN messages m ON m.conversation_id = k.conversation_id AND m.message_id = k.message_id
                   WHERE message_search MATCH ?1 AND (?2 IS NULL OR k.conversation_id = ?2)
                     AND (?4 IS NULL OR m.created_at >= ?4 AND m.created_at < ?5)
                     AND {LISTED_CONVERSATION}
                   ORDER BY m.created_at DESC LIMIT ?3)
             ORDER BY m.created_at DESC",
            HIGHLIGHT_START as u32, HIGHLIGHT_END as u32
        ))?;
        let (from, before) = millis(sent);
        let hits = statement
            .query_map(
                params![expression, conversation_id, limit as i64, from, before],
                search_hit,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }

    /// Searches preserved deleted messages (`deleted = 1 AND body_html != ''`), newest first.
    /// Does not touch the FTS5 index, so existing search callers exclude deleted messages unless
    /// they opt in here. Snippets wrap matched terms in `HIGHLIGHT_START` and `HIGHLIGHT_END`.
    pub fn search_deleted_messages(
        &self,
        query: &str,
        conversation_id: Option<&str>,
        scope: MessageScope<'_>,
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let mut sender_terms = Vec::new();
        let mut body_terms = Vec::new();
        for token in query.split_whitespace() {
            if let Some(rest) = token.strip_prefix(SENDER_FILTER) {
                let term = rest.trim().to_lowercase();
                if !term.is_empty() {
                    sender_terms.push(term);
                }
            } else {
                let term = token.trim().to_lowercase();
                if !term.is_empty() {
                    body_terms.push(term);
                }
            }
        }
        let connection = self.read()?;
        let (from, before) = millis(scope.sent);
        let mut statement = connection.prepare_cached(&format!(
            "SELECT k.conversation_id, k.message_id, k.sender_name, k.created_at, k.body_html, k.sender_id
             FROM messages k
             WHERE k.deleted = 1 AND k.body_html != ''
               AND (?1 IS NULL OR k.conversation_id = ?1)
               AND (?2 IS NULL OR k.sender_id = ?2)
               AND (?3 IS NULL OR k.created_at >= ?3 AND k.created_at < ?4)
               AND (?1 IS NOT NULL OR {LISTED_CONVERSATION})
             ORDER BY k.created_at DESC"
        ))?;
        let rows = statement.query_map(
            params![conversation_id, scope.user_id, from, before],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i64>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                ))
            },
        )?;
        let mut hits = Vec::new();
        for row in rows {
            let (conversation_id, message_id, sender_name, created_at_ms, body_html, sender_id) =
                row?;
            let sender_lower = sender_name.as_deref().unwrap_or_default().to_lowercase();
            if !sender_terms.iter().all(|term| sender_lower.contains(term)) {
                continue;
            }
            let plain = plain_text(&body_html);
            let plain_lower = plain.to_lowercase();
            if !body_terms.iter().all(|term| plain_lower.contains(term)) {
                continue;
            }
            let snippet = deleted_snippet(&plain, &body_terms);
            hits.push(SearchHit {
                conversation_id,
                message_id,
                sender_id,
                sender_name: resolved_name(sender_name),
                created_at: from_millis(created_at_ms),
                snippet,
            });
            if hits.len() >= limit {
                break;
            }
        }
        Ok(hits)
    }

    /// Like `search_messages`, restricted to `conversation_ids` before the limit applies.
    pub fn search_messages_in(
        &self,
        query: &str,
        conversation_ids: &[String],
        limit: usize,
    ) -> Result<Vec<SearchHit>> {
        let Some(expression) = match_expression(query) else {
            return Ok(Vec::new());
        };
        let connection = self.read()?;
        let mut statement = connection.prepare_cached(&format!(
            "SELECT k.conversation_id, k.message_id, m.sender_name, m.created_at,
                    snippet(message_search, 0, char({}), char({}), '...', {SNIPPET_TOKENS}), m.sender_id
             FROM message_search
             JOIN search_keys k ON k.id = message_search.rowid
             JOIN messages m ON m.conversation_id = k.conversation_id AND m.message_id = k.message_id
             WHERE message_search MATCH ?1
               AND message_search.rowid IN (
                   SELECT k.id FROM message_search
                   JOIN search_keys k ON k.id = message_search.rowid
                   JOIN messages m ON m.conversation_id = k.conversation_id AND m.message_id = k.message_id
                   WHERE message_search MATCH ?1 AND k.conversation_id IN (SELECT value FROM json_each(?2))
                     AND {LISTED_CONVERSATION}
                   ORDER BY m.created_at DESC LIMIT ?3)
             ORDER BY m.created_at DESC",
            HIGHLIGHT_START as u32, HIGHLIGHT_END as u32
        ))?;
        let hits = statement
            .query_map(
                params![expression, json_ids(conversation_ids), limit as i64],
                search_hit,
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }

    pub fn search_conversations(&self, query: &str, limit: usize) -> Result<Vec<ConversationHit>> {
        let Some(expression) = match_expression(query).filter(|_| !query.contains(SENDER_FILTER))
        else {
            return Ok(Vec::new());
        };
        let connection = self.read()?;
        let mut statement = connection.prepare_cached(
            "SELECT conversation_id, title FROM title_search WHERE title_search MATCH ?1 ORDER BY rank LIMIT ?2",
        )?;
        let hits = statement
            .query_map(params![expression, limit as i64], |row| {
                Ok(ConversationHit {
                    conversation_id: row.get(0)?,
                    title: row.get(1)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(hits)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expression_quotes_and_prefixes_every_word() {
        assert_eq!(match_expression("bud pla").unwrap(), "\"bud\"* \"pla\"*");
        assert_eq!(
            match_expression("from:ada rep\"ort").unwrap(),
            "sender : \"ada\"* \"rep\"\"ort\"*"
        );
        assert_eq!(match_expression("c# gui").unwrap(), "\"c#\" \"gui\"*");
    }

    #[test]
    fn expression_drops_punctuation_only_words() {
        assert!(match_expression("- ::").is_none());
        assert!(match_expression("   ").is_none());
    }

    #[test]
    fn single_letters_are_noise_but_digits_and_cjk_words_are_not() {
        assert_eq!(without_single_letters("node j"), "node");
        assert_eq!(without_single_letters("é j. (a в"), "");
        assert_eq!(without_single_letters("release 5 木"), "release 5 木");
        assert_eq!(without_single_letters("from:a js"), "from:a js");
        assert_eq!(without_single_letters("c# C++ c"), "c# C++");
    }

    #[test]
    fn the_messages_of_a_person_come_from_the_index_in_order() {
        let store = Store::open_in_memory().unwrap();
        let connection = store.read().unwrap();
        let mut statement = connection
            .prepare(&format!("EXPLAIN QUERY PLAN {}", newest_from_sender()))
            .unwrap();
        let plan: Vec<String> = statement
            .query_map(params!["ada", 10, 10, 0, 1], |row| row.get(3))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            plan[0].contains("messages_by_sender (sender_id=? AND created_at>? AND created_at<?)"),
            "{plan:?}"
        );
        assert!(
            !plan.iter().any(|step| step.contains("TEMP B-TREE")),
            "{plan:?}"
        );
    }

    #[test]
    fn search_deleted_messages_finds_preserved_deleted_bodies_and_highlights_match() {
        let store = Store::open_in_memory().unwrap();
        store
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO chats (id, kind, title) VALUES ('c1', 'group', 'Team')",
                [],
            )
            .unwrap();
        let live = MessageRecord {
            conversation_id: "c1".to_owned(),
            message_id: "m1".to_owned(),
            reply_to_id: None,
            sender_id: Some("ada".to_owned()),
            sender_name: Some("Ada Lovelace".to_owned()),
            created_at: DateTime::from_timestamp(1_700_000_000, 0).unwrap(),
            edited_at: None,
            deleted: false,
            body_html: "<p>Quarterly budget review</p>".to_owned(),
            attachments_json: "[]".to_owned(),
            reactions_json: "[]".to_owned(),
            mentions_json: "[]".to_owned(),
            sender_application_id: None,
            links_json: "[]".to_owned(),
            subject: None,
            call_event_json: None,
            importance: crate::models::MessageImportance::Normal,
            shared_in_main: false,
        };
        let mut deleted = live.clone();
        deleted.deleted = true;
        deleted.body_html.clear();
        store.upsert_messages(&[live]).unwrap();
        store.upsert_messages(&[deleted]).unwrap();

        // Standard FTS5 search still excludes deleted messages.
        assert!(
            store
                .search_messages("budget", None, 10)
                .unwrap()
                .is_empty()
        );

        // Opt-in deleted search finds the preserved body and highlights the match.
        let hits = store
            .search_deleted_messages("from:ada budget", Some("c1"), MessageScope::default(), 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].message_id, "m1");
        assert!(
            hits[0]
                .snippet
                .contains(&format!("{HIGHLIGHT_START}budget{HIGHLIGHT_END}"))
        );

        // Non-matching query returns nothing.
        assert!(
            store
                .search_deleted_messages("roadmap", Some("c1"), MessageScope::default(), 10)
                .unwrap()
                .is_empty()
        );
    }
}

fn deleted_snippet(plain: &str, body_terms: &[String]) -> String {
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lower = trimmed.to_lowercase();
    let Some(term) = body_terms.first() else {
        return trimmed.chars().take(PREVIEW_CHARACTERS as usize).collect();
    };
    let Some(match_byte) = lower.find(term) else {
        return trimmed.chars().take(PREVIEW_CHARACTERS as usize).collect();
    };
    let end_byte = (match_byte + term.len()).min(trimmed.len());
    // Ensure UTF-8 char boundaries even if case folding changed byte length.
    if !trimmed.is_char_boundary(match_byte) || !trimmed.is_char_boundary(end_byte) {
        return trimmed.chars().take(PREVIEW_CHARACTERS as usize).collect();
    }
    let before = &trimmed[..match_byte];
    let matched = &trimmed[match_byte..end_byte];
    let after = &trimmed[end_byte..];
    let prefix: String = before
        .chars()
        .rev()
        .take(60)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let suffix: String = after.chars().take(100).collect();
    format!(
        "{}{}{}{}{}{}",
        if prefix.len() < before.len() {
            "..."
        } else {
            ""
        },
        prefix,
        HIGHLIGHT_START,
        matched,
        HIGHLIGHT_END,
        suffix,
    )
}
