//! Pure-Rust workspace literal search tool (`search_files`) confined via [`harness::workspace::Workspace::resolve_read`].

use std::fs;
use std::path::{Path, PathBuf};

use async_trait::async_trait;
use harness::tool::{Tool, ToolCtx, ToolResult};
use serde_json::{Value, json};

/// Stable name `SearchFilesTool` is registered and invoked under.
pub(crate) const SEARCH_FILES_TOOL_NAME: &str = "search_files";

const DEFAULT_MAX_RESULTS: usize = 50;
const MAX_RESULTS_CAP: usize = 200;
const MAX_FILE_BYTES: u64 = 1024 * 1024;
const MAX_LINE_CHARS: usize = 200;
const YIELD_INTERVAL: usize = 16;
const LINE_YIELD_INTERVAL: usize = 1024;
const SKIPPED_NAMES: [&str; 3] = [".git", "target", "node_modules"];

/// Pure-Rust literal substring search tool scoped to the run's workspace.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct SearchFilesTool;

enum WorkItem {
    Dir(PathBuf),
    File(PathBuf),
}

struct SearchParams<'a> {
    query: &'a str,
    path: &'a str,
    case_sensitive: bool,
    max_results: usize,
}

#[async_trait]
impl Tool for SearchFilesTool {
    fn name(&self) -> &str {
        SEARCH_FILES_TOOL_NAME
    }

    fn schema(&self) -> Value {
        json!({
            "name": SEARCH_FILES_TOOL_NAME,
            "description": concat!(
                "Search UTF-8 text files in the workspace for a literal substring. ",
                "Accepts an optional workspace-relative file or directory `path` (default \".\"), ",
                "optional `case_sensitive` (default true), and optional `max_results` (default 50, max 200). ",
                "Skips `.git`, `target`, `node_modules`, symlinks, files over 1 MiB, and binary or non-UTF-8 files. ",
                "Returns deterministic lexicographic `path:line:text` matches."
            ),
            "input_schema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Non-empty literal substring to search for."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional workspace-relative file or directory to search (default \".\").",
                        "default": "."
                    },
                    "case_sensitive": {
                        "type": "boolean",
                        "description": "Whether matching is case-sensitive (default true).",
                        "default": true
                    },
                    "max_results": {
                        "type": "integer",
                        "description": "Maximum number of matching lines to return (default 50, clamped to 1..=200).",
                        "default": DEFAULT_MAX_RESULTS,
                        "minimum": 1,
                        "maximum": MAX_RESULTS_CAP
                    }
                },
                "required": ["query"]
            }
        })
    }

    async fn run(&self, input: Value, ctx: &ToolCtx) -> ToolResult {
        let params = match parse_search_params(&input) {
            Ok(params) => params,
            Err(msg) => return ToolResult::error(msg),
        };

        let resolved = match ctx.workspace().resolve_read(params.path) {
            Ok(resolved) => resolved,
            Err(violation) => return ToolResult::error(violation.to_string()),
        };

        let meta = match fs::symlink_metadata(&resolved) {
            Ok(meta) => meta,
            Err(err) => {
                return ToolResult::error(format!(
                    "search_files: cannot inspect `{}` ({:?}); supply an existing file or directory within the workspace",
                    params.path,
                    err.kind()
                ));
            }
        };

        if meta.file_type().is_symlink() {
            return ToolResult::error(format!(
                "search_files: path `{}` is a symlink; supply a regular file or directory within the workspace",
                params.path
            ));
        }

        let root = ctx.workspace().root();
        let needle_lower = (!params.case_sensitive).then(|| params.query.to_lowercase());
        let mut matches = Vec::new();
        let mut truncated = false;

        if meta.is_file() {
            if meta.len() <= MAX_FILE_BYTES {
                search_file(
                    &resolved,
                    root,
                    params.query,
                    needle_lower.as_deref(),
                    params.case_sensitive,
                    params.max_results,
                    &mut matches,
                    &mut truncated,
                )
                .await;
            }
        } else if meta.is_dir() {
            walk_and_search(
                resolved,
                root,
                &params,
                needle_lower.as_deref(),
                &mut matches,
                &mut truncated,
            )
            .await;
        } else {
            return ToolResult::error(format!(
                "search_files: path `{}` is neither a regular file nor a directory",
                params.path
            ));
        }

        if matches.is_empty() {
            return ToolResult::ok(format!(
                "0 matches for `{}` in `{}`",
                params.query, params.path
            ));
        }

        let match_count = matches.len();
        if truncated {
            matches.push(format!(
                "[truncated: results exceeded max_results ({}); narrow `path` or increase `max_results` (up to {MAX_RESULTS_CAP})]",
                params.max_results
            ));
        }
        let detail = matches.join("\n");

        let summary = if truncated {
            format!(
                "{match_count} matches (truncated at {}) for `{}` in `{}`",
                params.max_results, params.query, params.path
            )
        } else {
            format!(
                "{match_count} matches for `{}` in `{}`",
                params.query, params.path
            )
        };

        ToolResult::with_detail(summary, detail, ctx)
    }
}

fn parse_search_params(input: &Value) -> Result<SearchParams<'_>, String> {
    let Some(obj) = input.as_object() else {
        return Err("search_files: input must be a JSON object".to_owned());
    };

    let query = match obj.get("query") {
        Some(Value::String(s)) if !s.is_empty() => s.as_str(),
        Some(Value::String(_)) => {
            return Err("search_files: `query` must not be empty".to_owned());
        }
        Some(_) => {
            return Err("search_files: `query` must be a non-empty string".to_owned());
        }
        None => {
            return Err("search_files: missing required string field `query`".to_owned());
        }
    };

    let path = match obj.get("path") {
        None | Some(Value::Null) => ".",
        Some(Value::String(s)) if s.is_empty() => ".",
        Some(Value::String(s)) => s.as_str(),
        Some(_) => {
            return Err("search_files: `path` must be a string".to_owned());
        }
    };

    let case_sensitive = match obj.get("case_sensitive") {
        None | Some(Value::Null) => true,
        Some(Value::Bool(flag)) => *flag,
        Some(_) => {
            return Err("search_files: `case_sensitive` must be a boolean".to_owned());
        }
    };

    let max_results = match obj.get("max_results") {
        None | Some(Value::Null) => DEFAULT_MAX_RESULTS,
        Some(Value::Number(num)) => {
            let Some(raw) = num.as_u64() else {
                return Err("search_files: `max_results` must be a non-negative integer".to_owned());
            };
            usize::try_from(raw)
                .unwrap_or(MAX_RESULTS_CAP)
                .clamp(1, MAX_RESULTS_CAP)
        }
        Some(_) => {
            return Err("search_files: `max_results` must be a non-negative integer".to_owned());
        }
    };

    Ok(SearchParams {
        query,
        path,
        case_sensitive,
        max_results,
    })
}

async fn walk_and_search(
    start_dir: PathBuf,
    root: &Path,
    params: &SearchParams<'_>,
    needle_lower: Option<&str>,
    matches: &mut Vec<String>,
    truncated: &mut bool,
) {
    let mut stack = vec![WorkItem::Dir(start_dir)];
    let mut since_yield: usize = 0;

    while let Some(item) = stack.pop() {
        since_yield = since_yield.saturating_add(1);
        if since_yield >= YIELD_INTERVAL {
            since_yield = 0;
            tokio::task::yield_now().await;
        }

        match item {
            WorkItem::Dir(dir) => {
                let Ok(read) = fs::read_dir(&dir) else {
                    continue;
                };
                let mut children: Vec<_> = read.filter_map(Result::ok).collect();
                children.sort_by_key(fs::DirEntry::file_name);

                let mut pending = Vec::with_capacity(children.len());
                for entry in children {
                    let name = entry.file_name();
                    if name.to_str().is_some_and(|s| SKIPPED_NAMES.contains(&s)) {
                        continue;
                    }
                    let entry_path = entry.path();
                    let Ok(entry_meta) = fs::symlink_metadata(&entry_path) else {
                        continue;
                    };
                    if entry_meta.file_type().is_symlink() {
                        continue;
                    }
                    if entry_meta.is_dir() {
                        pending.push(WorkItem::Dir(entry_path));
                    } else if entry_meta.is_file() && entry_meta.len() <= MAX_FILE_BYTES {
                        pending.push(WorkItem::File(entry_path));
                    }
                }
                for child in pending.into_iter().rev() {
                    stack.push(child);
                }
            }
            WorkItem::File(file_path) => {
                search_file(
                    &file_path,
                    root,
                    params.query,
                    needle_lower,
                    params.case_sensitive,
                    params.max_results,
                    matches,
                    truncated,
                )
                .await;
                if *truncated {
                    break;
                }
            }
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "Internal single-file scan helper passes parsed search state directly without allocating a wrapper struct"
)]
async fn search_file(
    file_path: &Path,
    root: &Path,
    query: &str,
    needle_lower: Option<&str>,
    case_sensitive: bool,
    max_results: usize,
    matches: &mut Vec<String>,
    truncated: &mut bool,
) {
    let Ok(bytes) = fs::read(file_path) else {
        return;
    };
    let max_bytes = usize::try_from(MAX_FILE_BYTES).unwrap_or(usize::MAX);
    if bytes.len() > max_bytes || bytes.contains(&0) {
        return;
    }
    let Ok(text) = std::str::from_utf8(&bytes) else {
        return;
    };

    let rel = file_path.strip_prefix(root).unwrap_or(file_path);
    let rel_display = rel.to_string_lossy();
    let mut since_yield: usize = 0;

    for (idx, line) in text.lines().enumerate() {
        since_yield = since_yield.saturating_add(1);
        if since_yield >= LINE_YIELD_INTERVAL {
            since_yield = 0;
            tokio::task::yield_now().await;
        }

        let is_hit = if case_sensitive {
            line.contains(query)
        } else {
            let needle = needle_lower.unwrap_or_default();
            line.to_lowercase().contains(needle)
        };
        if !is_hit {
            continue;
        }

        if matches.len() >= max_results {
            *truncated = true;
            return;
        }

        let line_no = idx.saturating_add(1);
        let bounded = truncate_line(line, MAX_LINE_CHARS);
        matches.push(format!("{rel_display}:{line_no}:{bounded}"));
    }
}

fn truncate_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        return line.to_owned();
    }
    let keep = max_chars.saturating_sub(3);
    let mut out: String = line.chars().take(keep).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;

    use harness::tool::{StubOffloadSink, Tool, ToolCtx};
    use harness::workspace::Workspace;
    use serde_json::json;
    use tempfile::TempDir;

    use super::{MAX_FILE_BYTES, MAX_LINE_CHARS, SEARCH_FILES_TOOL_NAME, SearchFilesTool};

    struct TestWorkspace {
        _dir: TempDir,
        root: PathBuf,
        ctx: ToolCtx,
    }

    fn test_workspace() -> TestWorkspace {
        let dir = tempfile::tempdir().expect("create workspace tempdir");
        let root = dir.path().canonicalize().expect("canonicalize tempdir");
        let ws = Workspace::new(&root, None).expect("construct workspace");
        let ctx = ToolCtx::new(Arc::new(ws), Arc::new(StubOffloadSink));
        TestWorkspace {
            _dir: dir,
            root,
            ctx,
        }
    }

    fn write_file(root: &Path, rel: &str, contents: &[u8]) {
        let path = root.join(rel);
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).expect("create parent dirs");
        }
        fs::write(path, contents).expect("write fixture file");
    }

    #[test]
    fn name_and_schema_are_well_formed() {
        assert_eq!(
            SearchFilesTool.name(),
            SEARCH_FILES_TOOL_NAME,
            "tool name matches constant"
        );
        let schema = SearchFilesTool.schema();
        assert_eq!(schema["name"], "search_files", "schema name matches");
        assert_eq!(
            schema["input_schema"]["required"],
            json!(["query"]),
            "query is required"
        );
        assert_eq!(
            schema["input_schema"]["properties"]["case_sensitive"]["default"],
            json!(true),
            "case_sensitive defaults to true"
        );
        assert_eq!(
            schema["input_schema"]["properties"]["max_results"]["maximum"],
            json!(200),
            "max_results maximum is 200"
        );
    }

    #[tokio::test]
    async fn literal_search_is_deterministic_lexicographic_and_case_sensitive_by_default() {
        let tw = test_workspace();
        write_file(&tw.root, "z.txt", b"Hello world\nhello again\n");
        write_file(&tw.root, "a/first.txt", b"line 1\nHello from a\n");
        write_file(&tw.root, "b/second.txt", b"no match\n");

        let out = SearchFilesTool
            .run(json!({"query": "Hello"}), &tw.ctx)
            .await;
        assert!(!out.is_error, "search succeeds: {}", out.summary);
        assert_eq!(
            out.summary, "2 matches for `Hello` in `.`",
            "summary counts exact matches"
        );
        assert_eq!(
            out.detail.as_deref(),
            Some("a/first.txt:2:Hello from a\nz.txt:1:Hello world"),
            "matches ordered lexicographically in path:line:text format"
        );

        let ci_out = SearchFilesTool
            .run(json!({"query": "hello", "case_sensitive": false}), &tw.ctx)
            .await;
        assert!(!ci_out.is_error, "case-insensitive search succeeds");
        assert_eq!(
            ci_out.detail.as_deref(),
            Some("a/first.txt:2:Hello from a\nz.txt:1:Hello world\nz.txt:2:hello again"),
            "case_sensitive=false matches all casings in lexicographic order"
        );

        let none_out = SearchFilesTool
            .run(json!({"query": "absent-needle"}), &tw.ctx)
            .await;
        assert!(!none_out.is_error, "zero matches is not an error");
        assert_eq!(
            none_out.summary, "0 matches for `absent-needle` in `.`",
            "zero-match summary"
        );
        assert!(none_out.detail.is_none(), "zero matches has no detail");
    }

    #[tokio::test]
    async fn single_file_and_subdir_path_scoping_work() {
        let tw = test_workspace();
        write_file(&tw.root, "top.txt", b"needle top\n");
        write_file(&tw.root, "sub/one.txt", b"needle one\n");
        write_file(&tw.root, "sub/two.txt", b"needle two\n");

        let subdir_out = SearchFilesTool
            .run(json!({"query": "needle", "path": "sub"}), &tw.ctx)
            .await;
        assert!(!subdir_out.is_error, "subdir search succeeds");
        assert_eq!(
            subdir_out.detail.as_deref(),
            Some("sub/one.txt:1:needle one\nsub/two.txt:1:needle two"),
            "subdir scoping excludes top.txt"
        );

        let file_out = SearchFilesTool
            .run(json!({"query": "needle", "path": "sub/two.txt"}), &tw.ctx)
            .await;
        assert!(!file_out.is_error, "single-file search succeeds");
        assert_eq!(
            file_out.detail.as_deref(),
            Some("sub/two.txt:1:needle two"),
            "single-file path searches only that file"
        );
    }

    #[tokio::test]
    async fn invalid_inputs_missing_targets_and_escapes_steer_without_leaking_host_paths() {
        let tw = test_workspace();
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_file(outside.path(), "secret.txt", b"needle secret\n");
        std::os::unix::fs::symlink(outside.path(), tw.root.join("escape-link"))
            .expect("create escaping symlink");

        let root_str = tw.root.to_string_lossy().into_owned();
        let invalid_cases = [
            json!(null),
            json!({}),
            json!({"query": ""}),
            json!({"query": 42}),
            json!({"query": "needle", "path": 123}),
            json!({"query": "needle", "case_sensitive": "yes"}),
            json!({"query": "needle", "max_results": -1}),
            json!({"query": "needle", "max_results": 1.5}),
            json!({"query": "needle", "max_results": "5"}),
            json!({"query": "needle", "path": "missing-dir"}),
            json!({"query": "needle", "path": "../escape"}),
            json!({"query": "needle", "path": "/etc/passwd"}),
            json!({"query": "needle", "path": "escape-link"}),
            json!({"query": "needle", "path": "escape-link/secret.txt"}),
        ];

        for input in invalid_cases {
            let out = SearchFilesTool.run(input.clone(), &tw.ctx).await;
            assert!(
                out.is_error,
                "invalid input {input} must return steering error: {}",
                out.summary
            );
            assert!(
                !out.summary.contains(&root_str),
                "error summary must not leak host workspace path `{root_str}`: {}",
                out.summary
            );
        }
    }

    #[tokio::test]
    async fn skips_ignored_dirs_symlinks_oversized_binary_and_non_utf8_files() {
        let tw = test_workspace();
        let outside = tempfile::tempdir().expect("outside tempdir");
        write_file(outside.path(), "outside.txt", b"needle outside\n");

        write_file(&tw.root, ".git/config", b"needle git\n");
        write_file(&tw.root, "target/debug/out.txt", b"needle target\n");
        write_file(&tw.root, "node_modules/pkg/index.js", b"needle node\n");
        write_file(&tw.root, "good.txt", b"needle good\n");
        write_file(&tw.root, "binary.bin", b"needle\0binary\n");
        write_file(&tw.root, "invalid_utf8.dat", b"needle \xff\xfe\n");

        let oversized_len = usize::try_from(MAX_FILE_BYTES)
            .expect("MAX_FILE_BYTES fits usize")
            .saturating_add(16);
        let mut oversized = vec![b'x'; oversized_len];
        oversized[..6].copy_from_slice(b"needle");
        write_file(&tw.root, "oversized.txt", &oversized);

        fs::create_dir_all(tw.root.join("real_dir")).expect("create real_dir");
        write_file(&tw.root, "real_dir/inside.txt", b"needle real\n");
        std::os::unix::fs::symlink(tw.root.join("real_dir"), tw.root.join("dir_link"))
            .expect("create cyclic/dir symlink");
        std::os::unix::fs::symlink(tw.root.join("good.txt"), tw.root.join("file_link.txt"))
            .expect("create file symlink");
        std::os::unix::fs::symlink(outside.path(), tw.root.join("outside_dir_link"))
            .expect("create outside dir symlink");

        let out = SearchFilesTool
            .run(json!({"query": "needle"}), &tw.ctx)
            .await;
        assert!(!out.is_error, "search succeeds: {}", out.summary);
        assert_eq!(
            out.detail.as_deref(),
            Some("good.txt:1:needle good\nreal_dir/inside.txt:1:needle real"),
            "ignored dirs, symlinks, oversized, binary, and non-UTF-8 files are skipped"
        );

        let direct_symlink = SearchFilesTool
            .run(json!({"query": "needle", "path": "file_link.txt"}), &tw.ctx)
            .await;
        assert!(
            direct_symlink.is_error,
            "targeting a symlink directly returns steering error"
        );

        let direct_oversized = SearchFilesTool
            .run(json!({"query": "needle", "path": "oversized.txt"}), &tw.ctx)
            .await;
        assert!(
            !direct_oversized.is_error,
            "targeting oversized file skips cleanly without error"
        );
        assert!(
            direct_oversized.summary.starts_with("0 matches"),
            "oversized single file yields 0 matches"
        );
    }

    #[tokio::test]
    async fn enforces_line_char_cap_max_results_and_truncation_notice() {
        let tw = test_workspace();
        let long_prefix = "é".repeat(250);
        write_file(
            &tw.root,
            "lines.txt",
            format!("needle {long_prefix}\nneedle line2\nneedle line3\n").as_bytes(),
        );

        // Exact boundary (3 matches with max_results=3) -> NO truncation notice.
        let exact = SearchFilesTool
            .run(json!({"query": "needle", "max_results": 3}), &tw.ctx)
            .await;
        assert!(!exact.is_error, "exact boundary search succeeds");
        assert_eq!(
            exact.summary, "3 matches for `needle` in `.`",
            "exact boundary does not claim truncation"
        );
        let exact_detail = exact.detail.expect("exact detail");
        assert!(
            !exact_detail.contains("[truncated:"),
            "exact boundary omits truncation notice: {exact_detail}"
        );
        let first_line = exact_detail.lines().next().expect("first match line");
        let text_part = first_line
            .splitn(3, ':')
            .nth(2)
            .expect("path:line:text fields");
        assert_eq!(
            text_part.chars().count(),
            MAX_LINE_CHARS,
            "long multi-byte UTF-8 line capped at 200 chars"
        );
        assert!(
            text_part.ends_with("..."),
            "truncated line ends with ellipsis"
        );

        // Overflow (3 matches with max_results=2) -> truncation notice present.
        let capped = SearchFilesTool
            .run(json!({"query": "needle", "max_results": 2}), &tw.ctx)
            .await;
        assert!(!capped.is_error, "capped search succeeds");
        assert_eq!(
            capped.summary, "2 matches (truncated at 2) for `needle` in `.`",
            "overflow summary reports truncation"
        );
        let capped_detail = capped.detail.expect("capped detail");
        assert!(
            capped_detail.contains("[truncated: results exceeded max_results (2)"),
            "overflow detail includes truncation notice: {capped_detail}"
        );

        // max_results > 200 clamps to 200 and max_results == 0 clamps to 1.
        let clamped_zero = SearchFilesTool
            .run(json!({"query": "needle", "max_results": 0}), &tw.ctx)
            .await;
        assert!(
            clamped_zero.summary.contains("truncated at 1"),
            "max_results=0 clamps to 1"
        );

        let mut many_lines = String::new();
        for i in 1..=205 {
            many_lines.push_str("hit ");
            many_lines.push_str(&i.to_string());
            many_lines.push('\n');
        }
        write_file(&tw.root, "many.txt", many_lines.as_bytes());
        let clamped_max = SearchFilesTool
            .run(json!({"query": "hit", "max_results": 999}), &tw.ctx)
            .await;
        assert!(
            clamped_max
                .summary
                .contains("200 matches (truncated at 200)"),
            "max_results=999 clamps to 200: {}",
            clamped_max.summary
        );
    }
}
