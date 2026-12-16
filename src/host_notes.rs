use serde_json::{json, Value};
use std::collections::HashSet;

const MARK_CAP: u64 = 600;

pub const IMAGE_DELETED_MARK: &str = "[This message had one more image. It was in this chat until the deletion that a later note reports. You saw it in each answer that you gave below before that note.]";
pub const IMAGE_HIDDEN_MARK: &str = "[This message had one more image. It was in this chat until it was hidden from you, which a later note reports. You saw it in each answer that you gave below before that note.]";
pub const FILE_DELETED_MARK: &str = "[This message had one more file. It was in this chat until the deletion that a later note reports. You could read it in each answer that you gave below before that note.]";
pub const NAMED_FILE_DELETED_MARK: &str = "[The file that this message names was in this chat until the deletion that a later note reports. You could read it in each answer that you gave below before that note.]";
pub const EMPTY_TEXT_REMOVED: &str = "[Empty text removed]";
pub const UPLOADS_MAY_BE_MISSING: &str = "Files attached to user messages in this conversation may be missing from the uploads folder, and it is not known which. If you need a file from the uploads folder that the conversation names and it is not there, use its contents from the conversation if they are there; otherwise ask the user to attach it again. There is no need to mention this otherwise.";
pub const RESUMED_AFTER_PAUSE: &str = "This chat has resumed after a long pause. Before you act or answer about something that may have changed during the pause, check it again. Older tool results may now show a short placeholder: that means only that the text is no longer shown, not that the call failed or that you never saw it. Don't redo an action with side effects only because its result is hidden.";
pub const RESUMED_AFTER_WEB_PAUSE: &str = "This chat has resumed after a long pause. Before you act or answer about something that may have changed during the pause, check it again. Older tool results may now show a short placeholder: that means only that the text is no longer shown, not that the call failed or that you never saw it. An older web result may now show only the parts that you cited, with no placeholder, so it can look whole while its warnings and exceptions are hidden. For the rest of this chat, fetch such a page again before you apply it to anything new or say what it doesn't mention, unless opening its link has side effects. Don't redo an action with side effects only because its result is hidden.";

pub fn named_file_deleted_mark(name: &str) -> String {
    format!("[The file {name}, which this message names, was in this chat until the deletion that a later note reports. You could read it in each answer that you gave below before that note.]")
}

pub fn images_deleted_note(n: usize) -> String {
    if n == 1 { "An image that was attached earlier in this chat was deleted just before this message. A mark stands at its old place. An image that you can still see in this chat was not deleted. What you said about it up to now, you said while you could see it. You cannot see it now, so give no new detail of it. Do not open or recover any saved copy of it, even by its path. If the person asks about it or asks you to open it, tell them that it was deleted.".to_string() } else { format!("{n} images that were attached earlier in this chat were deleted just before this message. A mark stands at the old place of each. An image that you can still see in this chat was not deleted. What you said about them up to now, you said while you could see them. You cannot see them now, so give no new detail of them. Do not open or recover any saved copy of them, even by its path. If the person asks about them or asks you to open them, tell them that they were deleted.") }
}

pub fn images_hidden_note(n: usize) -> String {
    if n == 1 { "An image that was attached earlier in this chat was hidden from you just before this message. A mark stands at its old place. An image that you can still see in this chat was not hidden. What you said about it up to now, you said while you could see it. You cannot see it now, so give no new detail of it. Do not open or recover any saved copy of it, even by its path. If the person asks about it, tell them that it is hidden from you, that a file of this chat was deleted, that you cannot tell whether it was this image, and that they can send the image again.".to_string() } else { format!("{n} images that were attached earlier in this chat were hidden from you just before this message. A mark stands at the old place of each. An image that you can still see in this chat was not hidden. What you said about them up to now, you said while you could see them. You cannot see them now, so give no new detail of them. Do not open or recover any saved copy of them, even by its path. If the person asks about them, tell them that they are hidden from you, that a file of this chat was deleted, that you cannot tell whether it was one of these images, and that they can send the images again.") }
}

pub fn results_deleted_note(n: f64) -> String {
    let n = js_number(n);
    if n == "1" { "The result of a tool call earlier in this chat held an image that was deleted just before this message. A statement stands in that result's place. An image that you can still see in this chat was not deleted. What you said about the result up to now, you said while you could see it. You cannot see it now, so give no new detail of it. Do not open or recover any copy of the image, even by its path. If the person asks about it or asks you to open it, tell them that it was deleted.".to_string() } else { format!("The results of {n} tool calls earlier in this chat held images that were deleted just before this message. A statement stands in the place of each result. An image that you can still see in this chat was not deleted. What you said about them up to now, you said while you could see them. You cannot see them now, so give no new detail of them. Do not open or recover any copy of the images, even by its path. If the person asks about them or asks you to open them, tell them that they were deleted.") }
}

pub fn files_deleted_note(n: f64) -> String {
    let n = js_number(n);
    if n == "1" { "A file that was attached earlier in this chat was deleted earlier in this chat. A mark stands wherever the file or a read of it stood. A file that you can still read in this chat was not deleted. What you said about it up to now, you said while it was in this chat. It is not in this chat now, so give no new detail of it. Do not open or recover any saved copy of it, even by its path. If the person asks about it or asks you to open it, tell them that it was deleted. The place of this note says nothing about the person's message above it: that message can be about another file. Before you call a file deleted, find which file the person means.".to_string() } else { format!("{n} files that were attached earlier in this chat were deleted earlier in this chat. A mark stands wherever one of them or a read of it stood. A file that you can still read in this chat was not deleted. What you said about them up to now, you said while they were in this chat. They are not in this chat now, so give no new detail of them. Do not open or recover any saved copy of them, even by its path. If the person asks about them or asks you to open them, tell them that they were deleted. The place of this note says nothing about the person's message above it: that message can be about another file. Before you call a file deleted, find which file the person means.") }
}

fn js_number(n: f64) -> String {
    if n.fract() == 0.0 && n.abs() < 1e21 { format!("{}", n as i128) } else { n.to_string() }
}

fn mark_count(value: Option<&Value>) -> usize {
    match value.and_then(Value::as_f64) {
        Some(n) if n > 0.0 => (n.floor() as u64).min(MARK_CAP) as usize,
        _ => 0,
    }
}

pub fn marks(deleted_images: Option<&Value>, hidden_pictures: Option<&Value>, deleted_documents: Option<&Value>) -> Vec<&'static str> {
    let mut out = Vec::new();
    for (count, mark) in [
        (mark_count(deleted_images), IMAGE_DELETED_MARK),
        (mark_count(hidden_pictures), IMAGE_HIDDEN_MARK),
        (mark_count(deleted_documents), FILE_DELETED_MARK),
    ] {
        out.extend(std::iter::repeat_n(mark, count));
    }
    out
}

pub fn hidden_before_note(hidden_before: Option<&Value>, chat_hides_pictures: bool) -> Vec<String> {
    match hidden_before.and_then(Value::as_f64) {
        Some(n) if chat_hides_pictures && n >= 1.0 => vec![images_hidden_note((n.floor() as u64).min(MARK_CAP) as usize)],
        _ => Vec::new(),
    }
}

pub fn withdrawn_before_note(withdrawn_before: Option<&Value>, still_held: &HashSet<String>) -> Vec<String> {
    let gone = withdrawn_before
        .and_then(Value::as_array)
        .map_or(0, |ids| ids.iter().filter(|id| id.as_str().is_some_and(|id| !still_held.contains(id))).count());
    if gone > 0 { vec![images_deleted_note(gone)] } else { Vec::new() }
}

const HOST_FIELDS: [&str; 7] =
    ["withdrawnImages", "hiddenPictures", "withdrawnDocuments", "withdrawnBefore", "withdrawnFiles", "withdrawnResults", "hiddenBefore"];

pub fn has_host_fields(row: &Value) -> bool {
    HOST_FIELDS.iter().any(|field| row.get(*field).is_some())
}

#[derive(Default)]
pub struct Scan {
    chat_hides_pictures: bool,
    still_held: HashSet<String>,
}

impl Scan {
    pub fn of_rows<'a>(rows: impl Iterator<Item = &'a Value> + Clone) -> Scan {
        let number = |value: Option<&Value>| value.and_then(Value::as_f64).unwrap_or(0.0);
        let mut scan = Scan::default();
        let mut lists_deletions = false;
        for row in rows.clone() {
            match row.get("type").and_then(Value::as_str) {
                Some("attachment") => match row.pointer("/attachment/type").and_then(Value::as_str) {
                    Some("queued_command") => scan.chat_hides_pictures |= number(row.pointer("/attachment/hiddenPictures")) > 0.0,
                    Some("critical_system_reminder") => {
                        scan.chat_hides_pictures |= row.pointer("/attachment/content").and_then(Value::as_str) == Some(IMAGE_HIDDEN_MARK);
                    }
                    _ => {}
                },
                Some("user") => {
                    lists_deletions |= row.get("withdrawnBefore").is_some();
                    scan.chat_hides_pictures |= number(row.get("hiddenPictures")) > 0.0;
                }
                _ => {}
            }
        }
        if lists_deletions {
            scan.still_held = held_image_ids(rows);
        }
        scan
    }
}

fn saved_files(row: &Value) -> Option<&Vec<Value>> {
    match row.get("type").and_then(Value::as_str) {
        Some("user") => row.get("savedFiles"),
        Some("attachment") if row.pointer("/attachment/type").and_then(Value::as_str) == Some("queued_command") => {
            row.pointer("/attachment/savedFiles")
        }
        Some("system") if row.get("subtype").and_then(Value::as_str) == Some("compact_boundary") => {
            row.pointer("/compactMetadata/preCompactSavedFiles")
        }
        _ => None,
    }
    .and_then(Value::as_array)
}

fn string_ids(value: Option<&Value>) -> impl Iterator<Item = String> + '_ {
    value.and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str).map(str::to_lowercase)
}

fn held_image_ids<'a>(rows: impl Iterator<Item = &'a Value> + Clone) -> HashSet<String> {
    let mut by_path: std::collections::HashMap<&str, Vec<&str>> = std::collections::HashMap::new();
    for row in rows.clone() {
        for file in saved_files(row).into_iter().flatten() {
            if let (Some(id), Some(path)) = (file.get("file_uuid").and_then(Value::as_str), file.get("path").and_then(Value::as_str)) {
                by_path.entry(path).or_default().push(id);
            }
        }
    }
    let mut held = HashSet::new();
    for row in rows {
        match row.get("type").and_then(Value::as_str) {
            Some("user") => held.extend(string_ids(row.get("imageFileUuids"))),
            Some("attachment") => match row.pointer("/attachment/type").and_then(Value::as_str) {
                Some("queued_command") => held.extend(string_ids(row.pointer("/attachment/imageFileUuids"))),
                Some("file") if row.pointer("/attachment/content/type").and_then(Value::as_str) == Some("image") => {
                    if let Some(ids) = row.pointer("/attachment/filename").and_then(Value::as_str).and_then(|path| by_path.get(path)) {
                        held.extend(ids.iter().map(|id| id.to_lowercase()));
                    }
                }
                _ => {}
            },
            _ => {}
        }
    }
    held
}

pub fn notes_for_user_row(row: &Value, scan: &Scan) -> Vec<String> {
    let mut notes: Vec<String> = marks(row.get("withdrawnImages"), row.get("hiddenPictures"), row.get("withdrawnDocuments"))
        .into_iter()
        .map(str::to_string)
        .collect();
    notes.extend(hidden_before_note(row.get("hiddenBefore"), scan.chat_hides_pictures));
    notes.extend(withdrawn_before_note(row.get("withdrawnBefore"), &scan.still_held));
    if let Some(n) = row.get("withdrawnFiles").and_then(Value::as_f64).filter(|n| *n >= 1.0) {
        notes.push(files_deleted_note(n));
    }
    if let Some(n) = row.get("withdrawnResults").and_then(Value::as_f64).filter(|n| *n >= 1.0) {
        notes.push(results_deleted_note(n));
    }
    notes
}

pub fn note_row(note: &str) -> Value {
    json!({
        "type": "user",
        "isMeta": true,
        "message": {"role": "user", "content": [{"type": "text", "text": format!("<system-reminder>\n{note}\n</system-reminder>")}]},
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marks_follow_their_counts_and_stop_at_the_cap() {
        let none = marks(Some(&json!(0)), Some(&json!("2")), Some(&json!(-3)));
        assert!(none.is_empty());
        let marks = marks(Some(&json!(2.9)), Some(&json!(1)), Some(&json!(1)));
        assert_eq!(marks, [IMAGE_DELETED_MARK, IMAGE_DELETED_MARK, IMAGE_HIDDEN_MARK, FILE_DELETED_MARK]);
        assert_eq!(super::marks(Some(&json!(100000)), None, None).len(), 600);
        assert_eq!(super::marks(Some(&json!(0.5)), None, None).len(), 0);
    }

    #[test]
    fn earlier_deletions_count_only_ids_the_chat_no_longer_holds() {
        let held: HashSet<String> = ["a".to_string()].into();
        assert!(withdrawn_before_note(Some(&json!(["a"])), &held).is_empty());
        assert!(withdrawn_before_note(Some(&json!("a")), &held).is_empty());
        let one = withdrawn_before_note(Some(&json!(["a", "b", 7])), &held);
        assert_eq!(one, [images_deleted_note(1)]);
        let two = withdrawn_before_note(Some(&json!(["b", "c"])), &held);
        assert!(two[0].starts_with("2 images that were attached earlier in this chat were deleted just before this message."));
    }

    #[test]
    fn hidden_before_needs_a_hidden_picture_in_the_chat() {
        assert!(hidden_before_note(Some(&json!(3)), false).is_empty());
        assert!(hidden_before_note(Some(&json!(0)), true).is_empty());
        let note = hidden_before_note(Some(&json!(1000)), true);
        assert!(note[0].starts_with("600 images that were attached earlier in this chat were hidden from you"));
        assert!(hidden_before_note(Some(&json!(1)), true)[0].starts_with("An image that was attached earlier in this chat was hidden from you"));
    }

    #[test]
    fn a_user_row_gets_its_notes_in_the_references_order() {
        let rows = vec![
            json!({"type": "user", "imageFileUuids": ["AA"], "message": {"role": "user", "content": "x"}}),
            json!({"type": "user", "hiddenPictures": 1, "message": {"role": "user", "content": "y"}}),
            json!({
                "type": "user", "withdrawnImages": 1, "hiddenBefore": 2, "withdrawnBefore": ["aa", "gone"],
                "withdrawnFiles": 1, "withdrawnResults": 3, "message": {"role": "user", "content": "z"}
            }),
        ];
        let scan = Scan::of_rows(rows.iter());
        let notes = notes_for_user_row(&rows[2], &scan);
        assert_eq!(notes.len(), 5);
        assert_eq!(notes[0], IMAGE_DELETED_MARK);
        assert!(notes[1].starts_with("2 images that were attached earlier in this chat were hidden from you"));
        assert_eq!(notes[2], images_deleted_note(1));
        assert!(notes[3].starts_with("A file that was attached earlier in this chat was deleted"));
        assert!(notes[4].starts_with("The results of 3 tool calls earlier in this chat held images that were deleted"));
        assert!(has_host_fields(&rows[2]) && !has_host_fields(&rows[0]));
        assert!(notes_for_user_row(&rows[0], &scan).is_empty());
    }

    #[test]
    fn a_note_is_carried_as_a_system_reminder() {
        let row = note_row("hello");
        assert_eq!(row["message"]["content"][0]["text"], "<system-reminder>\nhello\n</system-reminder>");
        assert_eq!(row["isMeta"], true);
    }
}
