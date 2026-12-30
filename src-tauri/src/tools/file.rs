use std::collections::VecDeque;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::time::SystemTime;

use regex::Regex;
use serde_json::{json, Value};
use walkdir::WalkDir;

use crate::tools::workspace::{relative_display, tool_ok, Workspace, WorkspaceError};

/// Default per-file cap for `search_text` to avoid loading multi-GB assets.
const DEFAULT_SEARCH_MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;
/// Hard ceiling on filesystem entries visited by WalkDir, independent of match
/// count, so ignored-directory misses or sparse globs cannot scan forever.
const DEFAULT_MAX_VISITED_ENTRIES: usize = 50_000;
const BINARY_PEEK_BYTES: usize = 8192;
const MAX_BATCH_READ_FILES: usize = 20;
const MAX_BATCH_TOTAL_BYTES: usize = 1_048_576;

pub fn read_file(ws: &Workspace, args: &Value) -> Result<Value, WorkspaceError> {
    let single_path = args
        .get("path")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let has_paths_arg = args.get("paths").is_some();
    let batch_paths = if let Some(raw_paths) = args.get("paths") {
        let array = raw_paths
            .as_array()
            .ok_or_else(|| WorkspaceError::invalid_argument("paths must be an array of strings"))?;
        let mut collected = Vec::with_capacity(array.len());
        for item in array {
            let value = item
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    WorkspaceError::invalid_argument("paths entries must be non-empty strings")
                })?;
            collected.push(value.to_string());
        }
        collected
    } else {
        Vec::new()
    };

    let max_bytes = args
        .get("max_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(131_072) as usize;
    let start_line = args
        .get("start_line")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let end_line = args
        .get("end_line")
        .and_then(Value::as_u64)
        .map(|v| v as usize);

    if !has_paths_arg {
        let path =
            single_path.ok_or_else(|| WorkspaceError::invalid_argument("path is required"))?;
        return read_single_file(ws, path, max_bytes, start_line, end_line);
    }

    let mut requested = Vec::new();
    if let Some(primary) = single_path {
        requested.push(primary.to_string());
    }
    for item in batch_paths {
        if !requested.contains(&item) {
            requested.push(item);
        }
    }
    if requested.is_empty() {
        return Err(WorkspaceError::invalid_argument(
            "path or non-empty paths is required",
        ));
    }
    if requested.len() > MAX_BATCH_READ_FILES {
        return Err(WorkspaceError::invalid_argument(format!(
            "paths supports at most {MAX_BATCH_READ_FILES} files per call"
        )));
    }

    let mut files = Vec::with_capacity(requested.len());
    let mut remaining_budget = MAX_BATCH_TOTAL_BYTES;
    let mut first_success: Option<Value> = None;
    let mut first_error: Option<WorkspaceError> = None;

    for raw_path in &requested {
        let file_budget = max_bytes.min(remaining_budget.max(1));
        match read_single_file(ws, raw_path, file_budget, start_line, end_line) {
            Ok(payload) => {
                let bytes_read = payload
                    .get("bytes_read")
                    .and_then(Value::as_u64)
                    .unwrap_or(0) as usize;
                remaining_budget = remaining_budget.saturating_sub(bytes_read);
                if first_success.is_none() {
                    first_success = Some(payload.clone());
                }
                files.push(payload);
            }
            Err(err) => {
                let is_security = matches!(
                    &err,
                    WorkspaceError::Tool {
                        category: "security",
                        ..
                    } | WorkspaceError::ToolDetails {
                        category: "security",
                        ..
                    }
                );
                if is_security || requested.len() == 1 {
                    return Err(err);
                }
                files.push(json!({
                    "ok": false,
                    "path": raw_path,
                    "error": err.to_error_value()
                }));
                if first_error.is_none() {
                    first_error = Some(err);
                }
            }
        }
    }

    let Some(mut primary) = first_success else {
        return Err(first_error
            .unwrap_or_else(|| WorkspaceError::not_found("No readable files found in paths")));
    };
    if let Some(object) = primary.as_object_mut() {
        object.insert("file_count".into(), json!(files.len()));
        object.insert("files".into(), Value::Array(files));
    }
    Ok(tool_ok(primary))
}

fn read_single_file(
    ws: &Workspace,
    path: &str,
    max_bytes: usize,
    start_line: usize,
    end_line: Option<usize>,
) -> Result<Value, WorkspaceError> {
    let resolved = ws.resolve_read_path(path)?;
    if resolved.path.is_dir() {
        return Err(WorkspaceError::Tool {
            code: "IS_DIRECTORY",
            message: "Path is a directory.".into(),
            category: "validation",
            retryable: false,
        });
    }

    let file_len = fs::metadata(&resolved.path)
        .map_err(|_| WorkspaceError::not_found("File not found"))?
        .len();
    if file_len > STREAMING_READ_THRESHOLD {
        return read_file_streaming(
            &resolved.path,
            &resolved.display,
            max_bytes,
            start_line,
            end_line,
        );
    }
    let data = fs::read(&resolved.path).map_err(|_| WorkspaceError::not_found("File not found"))?;
    if data.iter().take(4096).any(|b| *b == 0) {
        return Err(WorkspaceError::Tool {
            code: "BINARY_FILE",
            message: "Binary file read blocked for text tool.".into(),
            category: "validation",
            retryable: false,
        });
    }
    let text = String::from_utf8(data).map_err(|_| WorkspaceError::Tool {
        code: "UNSUPPORTED_ENCODING",
        message: "File is not valid utf-8.".into(),
        category: "validation",
        retryable: false,
    })?;
    let lines: Vec<&str> = text.split_inclusive('\n').collect();
    let total_lines = lines.len();
    let end = end_line.unwrap_or(total_lines).min(total_lines);
    let selected: String = if end < start_line {
        String::new()
    } else {
        lines[(start_line - 1)..end].concat()
    };
    let (content, truncated, truncated_by) = truncate_bytes(&selected, max_bytes);
    let actual_end = if truncated && !content.is_empty() {
        start_line + content.lines().count().saturating_sub(1)
    } else {
        end
    };
    let mut warnings = Vec::new();
    if truncated {
        warnings.push("content truncated".to_string());
    }
    Ok(tool_ok(json!({
        "path": resolved.display,
        "content": content,
        "encoding": "utf-8",
        "start_line": start_line,
        "end_line": actual_end,
        "total_lines": total_lines,
        "total_bytes": text.len(),
        "bytes_read": content.len(),
        "truncated": truncated,
        "truncated_by": truncated_by,
        "warnings": warnings
    })))
}

/// Files above this size take the bounded-memory streaming path: output
/// content matches the in-memory path up to `max_bytes` / line range, but the
/// scanner stops once selection is complete so multi-GB files do not thrash
/// disk. When `scan_complete` is false, `total_lines` / `total_bytes` reflect
/// the scanned prefix rather than the full file.
const STREAMING_READ_THRESHOLD: u64 = 4 * 1024 * 1024;

#[allow(clippy::too_many_arguments)]
fn read_file_streaming(
    path: &Path,
    display: &str,
    max_bytes: usize,
    start_line: usize,
    end_line: Option<usize>,
) -> Result<Value, WorkspaceError> {
    let unsupported_encoding = || WorkspaceError::Tool {
        code: "UNSUPPORTED_ENCODING",
        message: "File is not valid utf-8.".into(),
        category: "validation",
        retryable: false,
    };
    let not_found = || WorkspaceError::not_found("File not found");

    let mut file = File::open(path).map_err(|_| not_found())?;
    let mut buf = vec![0u8; 64 * 1024];
    let mut utf8_carry: Vec<u8> = Vec::new();
    let mut seen: usize = 0;
    let mut last_byte: u8 = 0;
    let mut total_lines: usize = 0;
    let mut selected: Vec<u8> = Vec::new();
    let mut line_pending: Vec<u8> = Vec::new();
    let mut overflow = false;
    let mut hit_eof = false;

    loop {
        let read = file.read(&mut buf).map_err(|_| not_found())?;
        if read == 0 {
            hit_eof = true;
            break;
        }
        let chunk = &buf[..read];
        if seen < 4096 {
            let peek_end = (4096 - seen).min(read);
            if chunk[..peek_end].contains(&0) {
                return Err(WorkspaceError::Tool {
                    code: "BINARY_FILE",
                    message: "Binary file read blocked for text tool.".into(),
                    category: "validation",
                    retryable: false,
                });
            }
        }
        seen += read;
        last_byte = chunk[read - 1];

        // Incremental UTF-8 validation: only an incomplete trailing sequence
        // is carried across chunks, so memory stays O(chunk).
        let mut window = Vec::with_capacity(utf8_carry.len() + chunk.len());
        window.extend_from_slice(&utf8_carry);
        window.extend_from_slice(chunk);
        utf8_carry.clear();
        let valid_len = match std::str::from_utf8(&window) {
            Ok(_) => window.len(),
            Err(error) => {
                let valid_up_to = error.valid_up_to();
                if error.error_len().is_some() {
                    return Err(unsupported_encoding());
                }
                utf8_carry.extend_from_slice(&window[valid_up_to..]);
                valid_up_to
            }
        };

        consume_stream_lines(
            &window[..valid_len],
            &mut total_lines,
            &mut selected,
            &mut line_pending,
            &mut overflow,
            start_line,
            end_line,
            max_bytes,
        );
        // Selection is complete: stop scanning the rest of a multi-GB file.
        // Flush any in-progress line (no trailing newline yet) into selected.
        if selection_complete(overflow, total_lines, end_line) {
            if !line_pending.is_empty() {
                let line_no = total_lines + 1;
                if line_no >= start_line && end_line.is_none_or(|end| line_no <= end) {
                    append_capped(&mut selected, &line_pending, max_bytes, &mut overflow);
                }
                total_lines = line_no;
                line_pending.clear();
            }
            utf8_carry.clear();
            break;
        }
    }

    // Incomplete UTF-8 at EOF must match the in-memory path's from_utf8 error.
    // Early stop mid-file may leave a harmless incomplete carry — discard it.
    if hit_eof && !utf8_carry.is_empty() {
        return Err(unsupported_encoding());
    }

    // Trailing line without a final newline still counts (split_inclusive
    // semantics) and flushes any buffered selection bytes — only at true EOF.
    if hit_eof && seen > 0 && last_byte != b'\n' {
        let line_no = total_lines + 1;
        if line_no >= start_line && end_line.is_none_or(|end| line_no <= end) {
            append_capped(&mut selected, &line_pending, max_bytes, &mut overflow);
        }
        total_lines += 1;
    }

    let end = end_line.unwrap_or(total_lines).min(total_lines);
    let truncated = overflow;
    let (content, truncated_by) = if overflow {
        let mut cut = selected.len();
        while cut > 0 && std::str::from_utf8(&selected[..cut]).is_err() {
            cut -= 1;
        }
        (
            String::from_utf8(selected[..cut].to_vec()).map_err(|_| unsupported_encoding())?,
            Some("bytes"),
        )
    } else {
        (
            String::from_utf8(selected).map_err(|_| unsupported_encoding())?,
            None,
        )
    };
    let actual_end = if truncated && !content.is_empty() {
        start_line + content.lines().count().saturating_sub(1)
    } else {
        end
    };
    let mut warnings = Vec::new();
    if overflow {
        warnings.push("content truncated".to_string());
    }
    if !hit_eof {
        warnings.push("file scan stopped early after selection was complete".to_string());
    }
    Ok(tool_ok(json!({
        "path": display,
        "content": content,
        "encoding": "utf-8",
        "start_line": start_line,
        "end_line": actual_end,
        "total_lines": total_lines,
        "total_bytes": seen,
        "bytes_read": content.len(),
        "truncated": truncated,
        "truncated_by": truncated_by,
        "scan_complete": hit_eof,
        "warnings": warnings
    })))
}

/// Feed one validated chunk through the line selector. A line ends at '\n'
/// (never split by the utf-8 carry, which cannot contain ASCII), and only
/// in-range line bytes are ever retained, capped at `max_bytes`.
#[allow(clippy::too_many_arguments)]
fn consume_stream_lines(
    window: &[u8],
    total_lines: &mut usize,
    selected: &mut Vec<u8>,
    line_pending: &mut Vec<u8>,
    overflow: &mut bool,
    start_line: usize,
    end_line: Option<usize>,
    max_bytes: usize,
) {
    let mut idx = 0;
    while idx < window.len() {
        let line_no = *total_lines + 1;
        let in_range = line_no >= start_line && end_line.is_none_or(|end| line_no <= end);
        match window[idx..].iter().position(|&b| b == b'\n') {
            Some(rel) => {
                let line_end = idx + rel + 1;
                if in_range {
                    append_capped(line_pending, &window[idx..line_end], max_bytes, overflow);
                    append_capped(selected, line_pending, max_bytes, overflow);
                    line_pending.clear();
                }
                *total_lines += 1;
                idx = line_end;
            }
            None => {
                if in_range {
                    append_capped(line_pending, &window[idx..], max_bytes, overflow);
                }
                idx = window.len();
            }
        }
    }
}

/// Append `src` to `dst` but never let `dst` exceed `max_bytes`; mark
/// `overflow` when bytes are discarded, mirroring whole-selection truncation.
fn append_capped(dst: &mut Vec<u8>, src: &[u8], max_bytes: usize, overflow: &mut bool) {
    if dst.len() >= max_bytes {
        if !src.is_empty() {
            *overflow = true;
        }
        return;
    }
    let room = max_bytes - dst.len();
    if src.len() > room {
        dst.extend_from_slice(&src[..room]);
        *overflow = true;
    } else {
        dst.extend_from_slice(src);
    }
}

fn selection_complete(overflow: bool, total_lines: usize, end_line: Option<usize>) -> bool {
    if overflow {
        return true;
    }
    end_line.is_some_and(|end| total_lines >= end)
}

fn walk_allows_entry(
    ws: &Workspace,
    walk_root: &Path,
    entry: &walkdir::DirEntry,
    include_hidden: bool,
    include_ignored: bool,
) -> bool {
    let path = entry.path();
    if path == walk_root {
        return true;
    }
    !ws.is_ignored_path(path, include_hidden, include_ignored)
}

pub fn list_dir(ws: &Workspace, args: &Value) -> Result<Value, WorkspaceError> {
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let resolved = ws.resolve_read_path(path)?;
    if !resolved.path.is_dir() {
        return Err(WorkspaceError::not_a_directory("Path is not a directory"));
    }
    let recursive = args
        .get("recursive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_depth = args
        .get("max_depth")
        .and_then(Value::as_u64)
        .unwrap_or(1)
        .max(1) as usize;
    let max_entries = args
        .get("max_entries")
        .and_then(Value::as_u64)
        .unwrap_or(1000) as usize;
    let include_hidden = args
        .get("include_hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_ignored = args
        .get("include_ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut entries = Vec::new();
    let mut truncated = false;
    collect_dir_entries(
        ws,
        &resolved.path,
        &resolved.display,
        1,
        max_depth,
        recursive,
        include_hidden,
        include_ignored,
        max_entries,
        &mut entries,
        &mut truncated,
    );
    entries.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
    Ok(tool_ok(json!({
        "path": resolved.display,
        "entries": entries,
        "truncated": truncated,
        "warnings": if truncated { vec!["entry limit reached"] } else { vec![] }
    })))
}

pub fn list_files(ws: &Workspace, args: &Value) -> Result<Value, WorkspaceError> {
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let resolved = ws.resolve_read_path(path)?;
    if !resolved.path.is_dir() {
        return Err(WorkspaceError::not_a_directory("Path is not a directory"));
    }
    let patterns = list_files_patterns(args);
    let exclude_patterns = string_list_arg(args, "exclude_patterns");
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(5000) as usize;
    let max_visited = args
        .get("max_visited_entries")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_VISITED_ENTRIES as u64)
        .max(1) as usize;
    let include_hidden = args
        .get("include_hidden")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let include_ignored = args
        .get("include_ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let mut files = Vec::new();
    let mut truncated = false;
    let mut visit_budget_hit = false;
    let mut visited = 0usize;
    let walk_root = resolved.path.clone();
    for entry in WalkDir::new(&walk_root)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| {
            walk_allows_entry(ws, &walk_root, entry, include_hidden, include_ignored)
        })
        .filter_map(Result::ok)
    {
        visited += 1;
        if visited > max_visited {
            truncated = true;
            visit_budget_hit = true;
            break;
        }
        let p = entry.path();
        if p == walk_root.as_path() {
            continue;
        }
        if !ws.is_safe_read_path(p) {
            continue;
        }
        if !entry.file_type().is_file() && !entry.file_type().is_symlink() {
            continue;
        }
        let rel = relative_display(ws.root(), p);
        if !patterns.iter().any(|pat| glob_match(pat, &rel)) {
            continue;
        }
        if exclude_patterns.iter().any(|pat| glob_match(pat, &rel)) {
            continue;
        }
        let meta = p.symlink_metadata().ok();
        files.push(json!({
            "path": rel,
            "type": if entry.file_type().is_symlink() { "symlink" } else { "file" },
            "size_bytes": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "modified": meta.and_then(|m| format_mtime(m.modified().ok()))
        }));
        if files.len() >= max_results {
            truncated = true;
            break;
        }
    }
    files.sort_by(|a, b| a["path"].as_str().cmp(&b["path"].as_str()));
    let mut warnings = Vec::new();
    if truncated {
        warnings.push(if visit_budget_hit {
            "visit limit reached; directory walk stopped early".to_string()
        } else {
            "result limit reached".to_string()
        });
    }
    Ok(tool_ok(json!({
        "path": resolved.display,
        "files": files,
        "truncated": truncated,
        "visited_entries": visited.min(max_visited),
        "warnings": warnings
    })))
}

pub fn search_text(ws: &Workspace, args: &Value) -> Result<Value, WorkspaceError> {
    let query = args
        .get("query")
        .and_then(Value::as_str)
        .ok_or_else(|| WorkspaceError::invalid_argument("query is required"))?;
    let path = args.get("path").and_then(Value::as_str).unwrap_or(".");
    let resolved = ws.resolve_read_path(path)?;
    let use_regex = args.get("regex").and_then(Value::as_bool).unwrap_or(false);
    let case_sensitive = args
        .get("case_sensitive")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let max_results = args
        .get("max_results")
        .and_then(Value::as_u64)
        .unwrap_or(1000) as usize;
    let max_visited = args
        .get("max_visited_entries")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_MAX_VISITED_ENTRIES as u64)
        .max(1) as usize;
    let max_preview = args
        .get("max_preview_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(512) as usize;
    let max_file_bytes = args
        .get("max_file_bytes")
        .and_then(Value::as_u64)
        .unwrap_or(DEFAULT_SEARCH_MAX_FILE_BYTES)
        .max(1);
    let include_ignored = args
        .get("include_ignored")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    let (include_globs, exclude_globs) = search_globs(args);
    let context_lines = args
        .get("context_lines")
        .and_then(Value::as_u64)
        .unwrap_or(0) as usize;
    let matcher = build_matcher(query, use_regex, case_sensitive)?;

    let mut matches = Vec::new();
    let mut warnings = Vec::new();
    let mut skipped_large = 0usize;
    let mut skipped_binary = 0usize;
    let mut truncated = false;
    let mut visit_budget_hit = false;
    let mut visited = 0usize;

    let mut consider_file = |p: &Path| {
        if matches.len() >= max_results {
            truncated = true;
            return false;
        }
        if !ws.is_safe_read_path(p) {
            return true;
        }
        let rel = relative_display(ws.root(), p);
        if !passes_glob_filters(&rel, &include_globs, &exclude_globs) {
            return true;
        }
        let meta = match p.metadata() {
            Ok(m) if m.is_file() => m,
            _ => return true,
        };
        if meta.len() > max_file_bytes {
            skipped_large += 1;
            return true;
        }
        match file_text_eligibility(p) {
            FileEligibility::Binary => {
                skipped_binary += 1;
                return true;
            }
            FileEligibility::Unreadable => return true,
            FileEligibility::Text => {}
        }
        let stop = search_file_streaming(
            p,
            &rel,
            &matcher,
            context_lines,
            max_preview,
            max_results,
            &mut matches,
        );
        if stop {
            truncated = true;
            return false;
        }
        true
    };

    if resolved.path.is_file() {
        let _ = consider_file(&resolved.path);
    } else {
        let walk_root = resolved.path.clone();
        for entry in WalkDir::new(&walk_root)
            .follow_links(false)
            .into_iter()
            .filter_entry(|entry| walk_allows_entry(ws, &walk_root, entry, false, include_ignored))
            .filter_map(Result::ok)
        {
            visited += 1;
            if visited > max_visited {
                truncated = true;
                visit_budget_hit = true;
                break;
            }
            if !entry.file_type().is_file() {
                continue;
            }
            if !consider_file(entry.path()) {
                break;
            }
        }
    }

    if truncated {
        warnings.push(if visit_budget_hit {
            "visit limit reached; directory walk stopped early".to_string()
        } else {
            "result limit reached; scan stopped early".to_string()
        });
    }
    if skipped_large > 0 {
        warnings.push(format!(
            "skipped {skipped_large} file(s) larger than max_file_bytes ({max_file_bytes})"
        ));
    }
    if skipped_binary > 0 {
        warnings.push(format!(
            "skipped {skipped_binary} binary or non-utf8 file(s)"
        ));
    }

    Ok(tool_ok(json!({
        "query": query,
        "matches": matches,
        "total_matches": matches.len(),
        "truncated": truncated,
        "max_file_bytes": max_file_bytes,
        "visited_entries": visited.min(max_visited),
        "skipped_large_files": skipped_large,
        "skipped_binary_files": skipped_binary,
        "warnings": warnings
    })))
}

enum FileEligibility {
    Text,
    Binary,
    Unreadable,
}

fn file_text_eligibility(path: &Path) -> FileEligibility {
    let mut file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return FileEligibility::Unreadable,
    };
    let mut buf = [0u8; BINARY_PEEK_BYTES];
    let n = match file.read(&mut buf) {
        Ok(n) => n,
        Err(_) => return FileEligibility::Unreadable,
    };
    if buf[..n].contains(&0) {
        return FileEligibility::Binary;
    }
    FileEligibility::Text
}

/// Stream a file line-by-line. Returns true when `max_results` is reached.
fn search_file_streaming(
    path: &Path,
    rel: &str,
    matcher: &Matcher,
    context_lines: usize,
    max_preview: usize,
    max_results: usize,
    matches: &mut Vec<Value>,
) -> bool {
    let file = match File::open(path) {
        Ok(f) => f,
        Err(_) => return false,
    };
    let reader = BufReader::new(file);
    let mut recent: VecDeque<String> = VecDeque::with_capacity(context_lines.max(1));
    let mut pending: Vec<PendingMatch> = Vec::new();
    let mut line_no = 0usize;

    for line_res in reader.lines() {
        let line = match line_res {
            Ok(l) => l,
            Err(_) => {
                // Invalid UTF-8 mid-file: drop unfinished context and stop this file.
                flush_pending(&mut pending, matches, max_results);
                return matches.len() >= max_results;
            }
        };
        line_no += 1;

        // Feed "after" context for earlier hits.
        if context_lines > 0 {
            for pend in &mut pending {
                if pend.after.len() < context_lines {
                    pend.after.push(line.clone());
                }
            }
            while pending
                .first()
                .is_some_and(|front| front.after.len() >= context_lines)
            {
                let done = pending.remove(0);
                matches.push(done.into_value());
                if matches.len() >= max_results {
                    return true;
                }
            }
        }

        if matcher.is_match(&line) {
            let preview = preview_line(&line, max_preview);
            if context_lines == 0 {
                matches.push(json!({
                    "path": rel,
                    "line": line_no,
                    "column": 1,
                    "preview": preview
                }));
                if matches.len() >= max_results {
                    return true;
                }
            } else {
                pending.push(PendingMatch {
                    path: rel.to_string(),
                    line: line_no,
                    preview,
                    before: recent.iter().cloned().collect(),
                    after: Vec::new(),
                });
            }
        }

        if context_lines > 0 {
            recent.push_back(line);
            while recent.len() > context_lines {
                recent.pop_front();
            }
        }
    }

    // EOF: emit remaining pending with partial after context.
    for pend in pending {
        matches.push(pend.into_value());
        if matches.len() >= max_results {
            return true;
        }
    }
    false
}

struct PendingMatch {
    path: String,
    line: usize,
    preview: String,
    before: Vec<String>,
    after: Vec<String>,
}

impl PendingMatch {
    fn into_value(self) -> Value {
        json!({
            "path": self.path,
            "line": self.line,
            "column": 1,
            "preview": self.preview,
            "before": self.before,
            "after": self.after
        })
    }
}

fn preview_line(line: &str, max_preview: usize) -> String {
    if line.len() <= max_preview {
        return line.to_string();
    }
    let mut end = max_preview;
    while end > 0 && !line.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...", &line[..end])
}

fn flush_pending(pending: &mut Vec<PendingMatch>, matches: &mut Vec<Value>, max_results: usize) {
    for pend in pending.drain(..) {
        if matches.len() >= max_results {
            break;
        }
        matches.push(pend.into_value());
    }
}

fn build_matcher(
    query: &str,
    use_regex: bool,
    case_sensitive: bool,
) -> Result<Matcher, WorkspaceError> {
    if use_regex {
        let pattern = if case_sensitive {
            Regex::new(query)
        } else {
            Regex::new(&format!("(?i:{query})"))
        }
        .map_err(|e| WorkspaceError::invalid_argument(format!("Invalid regex: {e}")))?;
        Ok(Matcher::Regex(pattern))
    } else if case_sensitive {
        Ok(Matcher::Literal(query.to_string()))
    } else {
        Ok(Matcher::Literal(query.to_lowercase()))
    }
}

enum Matcher {
    Regex(Regex),
    Literal(String),
}

impl Matcher {
    fn is_match(&self, line: &str) -> bool {
        match self {
            Matcher::Regex(re) => re.is_match(line),
            Matcher::Literal(lit) => {
                if lit.chars().any(|c| c.is_uppercase()) {
                    line.contains(lit.as_str())
                } else {
                    line.to_lowercase().contains(lit)
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_dir_entries(
    ws: &Workspace,
    dir: &Path,
    display: &str,
    depth: usize,
    max_depth: usize,
    recursive: bool,
    include_hidden: bool,
    include_ignored: bool,
    max_entries: usize,
    entries: &mut Vec<Value>,
    truncated: &mut bool,
) {
    let read_dir = match fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(_) => return,
    };
    for item in read_dir.flatten() {
        if *truncated {
            return;
        }
        let p = item.path();
        if ws.is_ignored_path(&p, include_hidden, include_ignored) {
            continue;
        }
        let name = item.file_name().to_string_lossy().into_owned();
        let rel = if display == "." {
            name.clone()
        } else {
            format!("{display}/{name}")
        };
        let ft = item.file_type().ok();
        let entry_type = if ft.as_ref().map(|t| t.is_symlink()).unwrap_or(false) {
            "symlink"
        } else if ft.as_ref().map(|t| t.is_dir()).unwrap_or(false) {
            "directory"
        } else if ft.as_ref().map(|t| t.is_file()).unwrap_or(false) {
            "file"
        } else {
            "other"
        };
        let meta = item.metadata().ok();
        entries.push(json!({
            "name": name,
            "path": rel.replace('\\', "/"),
            "type": entry_type,
            "size_bytes": meta.as_ref().map(|m| m.len()).unwrap_or(0),
            "modified": meta.and_then(|m| format_mtime(m.modified().ok())),
            "is_hidden": name.starts_with('.'),
            "is_ignored": false
        }));
        if entries.len() >= max_entries {
            *truncated = true;
            return;
        }
        if recursive && depth < max_depth && entry_type == "directory" && !p.is_symlink() {
            collect_dir_entries(
                ws,
                &p,
                &rel.replace('\\', "/"),
                depth + 1,
                max_depth,
                recursive,
                include_hidden,
                include_ignored,
                max_entries,
                entries,
                truncated,
            );
        }
    }
}

fn truncate_bytes(text: &str, max_bytes: usize) -> (String, bool, Option<&'static str>) {
    let bytes = text.as_bytes();
    if bytes.len() <= max_bytes {
        return (text.to_string(), false, None);
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    (text[..end].to_string(), true, Some("bytes"))
}

fn string_list_arg(args: &Value, key: &str) -> Vec<String> {
    args.get(key)
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|v| v.as_str().map(str::to_string))
                .collect()
        })
        .unwrap_or_default()
}

fn list_files_patterns(args: &Value) -> Vec<String> {
    let patterns = string_list_arg(args, "patterns");
    if !patterns.is_empty() {
        return patterns;
    }
    if let Some(glob) = args.get("glob").and_then(Value::as_str) {
        if !glob.is_empty() {
            return vec![glob.to_string()];
        }
    }
    vec!["**/*".to_string()]
}

fn search_globs(args: &Value) -> (Vec<String>, Vec<String>) {
    let mut include = string_list_arg(args, "include_globs");
    if let Some(glob) = args.get("glob").and_then(Value::as_str) {
        if !glob.is_empty() {
            include.push(glob.to_string());
        }
    }
    (include, string_list_arg(args, "exclude_globs"))
}

fn passes_glob_filters(rel: &str, include: &[String], exclude: &[String]) -> bool {
    if !include.is_empty() && !include.iter().any(|pat| glob_match(pat, rel)) {
        return false;
    }
    !exclude.iter().any(|pat| glob_match(pat, rel))
}

fn glob_match(pattern: &str, path: &str) -> bool {
    let pat = pattern.replace('\\', "/");
    let p = path.replace('\\', "/");
    if pat == "**/*" || pat == "*" {
        return true;
    }
    if let Some(suffix) = pat.strip_prefix("**/") {
        return simple_glob(suffix, &p) || p.split('/').any(|part| simple_glob(suffix, part));
    }
    simple_glob(&pat, &p)
}

fn simple_glob(pattern: &str, text: &str) -> bool {
    glob::Pattern::new(pattern)
        .map(|p| p.matches(text))
        .unwrap_or(false)
}

fn format_mtime(st: Option<SystemTime>) -> Option<String> {
    st.map(|t| {
        let d = t.duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        format!("{}.{:03}Z", d.as_secs(), d.subsec_millis())
    })
}

#[cfg(test)]
mod streaming_tests {
    use super::*;

    /// Reference (pre-fix) semantics reimplemented compactly, used as the
    /// oracle for the streaming path on inputs above the threshold.
    fn legacy_reference(
        content: &str,
        max_bytes: usize,
        start_line: usize,
        end_line: Option<usize>,
    ) -> Value {
        let lines: Vec<&str> = content.split_inclusive('\n').collect();
        let total_lines = lines.len();
        let end = end_line.unwrap_or(total_lines).min(total_lines);
        let selected: String = if end < start_line {
            String::new()
        } else {
            lines[(start_line - 1)..end].concat()
        };
        let (content, truncated, truncated_by) = {
            let bytes = selected.as_bytes();
            if bytes.len() <= max_bytes {
                (selected.clone(), false, None)
            } else {
                let mut cut = max_bytes;
                while cut > 0 && !selected.is_char_boundary(cut) {
                    cut -= 1;
                }
                (selected[..cut].to_string(), true, Some("bytes"))
            }
        };
        let actual_end = if truncated && !content.is_empty() {
            start_line + content.lines().count().saturating_sub(1)
        } else {
            end
        };
        json!({
            "content": content,
            "start_line": start_line,
            "end_line": actual_end,
            "total_lines": total_lines,
            "bytes_read": content.len(),
            "truncated": truncated,
            "truncated_by": truncated_by,
        })
    }

    fn compare(body: String, max_bytes: usize, start_line: usize, end_line: Option<usize>) {
        let dir =
            std::env::temp_dir().join(format!("ctm-stream-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("big.txt");
        std::fs::write(&path, &body).unwrap();
        let streamed =
            read_file_streaming(&path, "big.txt", max_bytes, start_line, end_line).unwrap();
        let expect = legacy_reference(&body, max_bytes, start_line, end_line);
        for key in [
            "content",
            "start_line",
            "end_line",
            "bytes_read",
            "truncated",
            "truncated_by",
        ] {
            assert_eq!(
                streamed.get(key).unwrap(),
                expect.get(key).unwrap(),
                "mismatch on {key} (max={max_bytes}, start={start_line}, end={end_line:?})"
            );
        }
        let total_bytes = streamed.get("total_bytes").unwrap().as_u64().unwrap();
        assert!(
            total_bytes <= body.len() as u64,
            "scanned more bytes than the file contains"
        );
        // Early-stop after selection may leave total_lines below the full-file count.
        let warnings = streamed
            .get("warnings")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default();
        let early = warnings
            .iter()
            .any(|w| w.as_str().is_some_and(|s| s.contains("stopped early")));
        if early {
            assert!(
                streamed.get("total_lines").unwrap().as_u64().unwrap()
                    <= expect.get("total_lines").unwrap().as_u64().unwrap()
            );
            assert!(total_bytes < body.len() as u64 || expect["truncated"] == true);
        } else {
            assert_eq!(
                streamed.get("total_lines").unwrap(),
                expect.get("total_lines").unwrap()
            );
            assert_eq!(total_bytes, body.len() as u64);
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn streaming_matches_legacy_semantics() {
        let mut body = String::new();
        for i in 0..200_000 {
            body.push_str(&format!(
                "line-{i:06} with some ASCII content plus 中文与 emoji 🌬\n"
            ));
        }
        body.push_str("final line without newline");
        // Exercise: full read, ranges, truncation at ascii and multibyte boundaries.
        compare(body.clone(), 131_072, 1, None);
        compare(body.clone(), 131_072, 50_000, Some(150_000));
        compare(body.clone(), 7, 1, None);
        compare(body.clone(), 131_072, 200_000, None);
        compare(body.clone(), 131_072, 5, Some(3)); // end < start
        compare("no newline at all".repeat(1000), 64, 1, None); // single giant line
    }

    #[test]
    fn streaming_stops_before_eof_once_max_bytes_filled() {
        let dir = std::env::temp_dir().join(format!(
            "ctm-stream-early-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("huge.txt");
        // ~8 MiB of lines — well above a 1 KiB content cap.
        let line = "abcdefghijklmnopqrstuvwxyz\n";
        let mut body = String::new();
        while body.len() < 8 * 1024 * 1024 {
            body.push_str(line);
        }
        std::fs::write(&path, &body).unwrap();
        let streamed = read_file_streaming(&path, "huge.txt", 1024, 1, None).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert_eq!(streamed["truncated"], true);
        assert!(streamed["total_bytes"].as_u64().unwrap() < body.len() as u64);
        let warnings = streamed["warnings"].as_array().unwrap();
        assert!(warnings
            .iter()
            .any(|w| w.as_str().unwrap().contains("stopped early")));
    }

    fn stream_bytes(bytes: &[u8]) -> Result<Value, WorkspaceError> {
        let dir =
            std::env::temp_dir().join(format!("ctm-stream-adv-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.bin");
        std::fs::write(&path, bytes).unwrap();
        let result = read_file_streaming(&path, "f.bin", 1024, 1, None);
        std::fs::remove_dir_all(&dir).ok();
        result
    }

    #[test]
    fn incomplete_utf8_at_eof_errors() {
        let err = stream_bytes(&[0xE4]).unwrap_err();
        assert!(
            format!("{err:?}").contains("UNSUPPORTED_ENCODING")
                || format!("{err}").contains("utf-8")
        );
    }

    #[test]
    fn incomplete_utf8_after_valid_line_errors() {
        let mut bytes = b"hello\n".to_vec();
        bytes.push(0xE4);
        let err = stream_bytes(&bytes).unwrap_err();
        assert!(
            format!("{err:?}").contains("UNSUPPORTED_ENCODING")
                || format!("{err}").contains("utf-8")
        );
    }

    #[test]
    fn utf8_straddling_chunk_boundary_ok() {
        let mut body = vec![b'x'; 65535];
        body.extend_from_slice("中".as_bytes());
        body.push(b'\n');
        let dir = std::env::temp_dir().join(format!(
            "ctm-stream-chunk-{}",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("f.txt");
        std::fs::write(&path, &body).unwrap();
        let v = read_file_streaming(&path, "f.txt", 70_000, 1, None).unwrap();
        std::fs::remove_dir_all(&dir).ok();
        assert!(v
            .get("content")
            .and_then(|c| c.as_str())
            .unwrap()
            .contains('中'));
    }
}

#[cfg(test)]
mod walk_bound_tests {
    use super::*;
    use crate::tools::workspace::Workspace;
    use serde_json::json;
    use std::fs;

    fn temp_workspace() -> (tempfile::TempDir, Workspace) {
        let dir = tempfile::tempdir().expect("tempdir");
        let ws = Workspace::new(dir.path().to_path_buf()).expect("workspace");
        (dir, ws)
    }

    #[test]
    fn list_files_prunes_ignored_directories() {
        let (_dir, ws) = temp_workspace();
        fs::create_dir_all(ws.root().join("src")).unwrap();
        fs::write(ws.root().join("src/main.rs"), "fn main() {}").unwrap();
        fs::create_dir_all(ws.root().join("node_modules/pkg")).unwrap();
        // Seed a huge ignored subtree that must not be visited.
        for i in 0..200 {
            fs::write(
                ws.root().join(format!("node_modules/pkg/file-{i}.js")),
                "ignored",
            )
            .unwrap();
        }

        let out = list_files(
            &ws,
            &json!({
                "path": ".",
                "patterns": ["**/*"],
                "max_visited_entries": 50
            }),
        )
        .expect("list_files");
        let files = out["files"].as_array().unwrap();
        assert!(files.iter().any(|f| f["path"] == "src/main.rs"));
        assert!(files
            .iter()
            .all(|f| !f["path"].as_str().unwrap().contains("node_modules")));
        assert!(out["visited_entries"].as_u64().unwrap() < 50);
    }

    #[test]
    fn list_files_respects_visit_budget() {
        let (_dir, ws) = temp_workspace();
        fs::create_dir_all(ws.root().join("many")).unwrap();
        for i in 0..40 {
            fs::write(ws.root().join(format!("many/f-{i}.txt")), "x").unwrap();
        }
        let out = list_files(
            &ws,
            &json!({
                "path": ".",
                "patterns": ["**/*"],
                "max_results": 1000,
                "max_visited_entries": 10
            }),
        )
        .expect("list_files");
        assert_eq!(out["truncated"], true);
        assert!(out["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .any(|w| w.as_str().unwrap().contains("visit limit")));
    }

    #[test]
    fn search_text_prunes_ignored_directories() {
        let (_dir, ws) = temp_workspace();
        fs::create_dir_all(ws.root().join("src")).unwrap();
        fs::write(ws.root().join("src/hit.txt"), "needle here").unwrap();
        fs::create_dir_all(ws.root().join("target/debug")).unwrap();
        for i in 0..100 {
            fs::write(
                ws.root().join(format!("target/debug/obj-{i}.o")),
                format!("needle in binary noise {i}"),
            )
            .unwrap();
        }
        let out = search_text(
            &ws,
            &json!({
                "path": ".",
                "query": "needle",
                "max_visited_entries": 80
            }),
        )
        .expect("search_text");
        let matches = out["matches"].as_array().unwrap();
        assert_eq!(matches.len(), 1);
        assert!(matches[0]["path"].as_str().unwrap().contains("src/hit.txt"));
    }
}
