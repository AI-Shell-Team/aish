pub(crate) const DESCRIPTION: &str = "\
Search file contents using a regex pattern. In the main session, prefer Agent(subagent_type=explore) \
for open-ended multi-round content search instead of many greps here. Inside a sub-agent, narrow \
scope with path/include and prefer glob first when paths are unknown.";

pub(crate) const PROMPT: &str = r#"Use this tool to search text inside files.

Usage:
- Use regex patterns for content search.
- When paths are unknown, use glob first to find candidate files, then grep with a tighter scope.
- Use `path` for one file or a directory; omit it to search the current working directory.
- `root` is accepted as a directory-only alias for `path`; do not pass both.
- Use include to restrict matches to file names such as *.conf or app*.log.
- If a directory cannot be read or a file is too large to scan, the result
  states that the search was incomplete and lists the skipped paths.
- Avoid repeating the same pattern across overlapping trees."#;

pub(crate) fn parameters() -> serde_json::Value {
    serde_json::json!({
        "type": "object",
        "additionalProperties": false,
        "properties": {
            "pattern": {
                "type": "string",
                "description": "Regex pattern to search for."
            },
            "path": {
                "type": "string",
                "description": "Optional file or directory to search. Defaults to the current working directory."
            },
            "root": {
                "type": "string",
                "description": "Optional directory alias for `path`. Defaults to the current working directory."
            },
            "include": {
                "type": "string",
                "description": "Optional glob filter for file names, e.g. *.py, app*.log or *.rs."
            }
        },
        "required": ["pattern"]
    })
}
