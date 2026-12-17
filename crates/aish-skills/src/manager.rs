use std::collections::HashMap;
use std::io::Read;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

use aish_core::SkillSource;

use crate::models::*;

/// Regex to extract YAML frontmatter from markdown files.
const FRONTMATTER_REGEX: &str = r"(?s)^---\s*\n(.*?)\n---\s*\n";

/// Identity of the file being loaded.
///
/// Captured from the open handle and compared with the path around the read
/// and quarantine check. A registry reinstall swaps the whole skill directory
/// by rename, so the bytes read and the `.untrusted` state must be bound to
/// the same file identity rather than sampled independently from the path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileIdentity {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

impl FileIdentity {
    fn from_metadata(meta: &std::fs::Metadata) -> Self {
        Self {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        }
    }

    fn of(path: &Path) -> std::io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        Ok(Self::from_metadata(&meta))
    }
}

/// Discovers, loads, and manages skill plugins from filesystem directories.
pub struct SkillManager {
    /// Winning skill per name: the live catalog AI consumers read.
    skills: HashMap<String, Skill>,
    /// Every parsed skill keyed by file path, including shadowed candidates.
    /// `skills` is derived from this by source precedence, so reloading or
    /// deleting one file cannot corrupt which candidate wins.
    candidates: HashMap<String, Skill>,
    skills_version: u64,
    /// Set when this process ran the one-shot legacy seed migration and moved
    /// at least one skill. Consumed by the interactive shell for a tip.
    seed_migration_notice: Option<crate::migrate_seeded::SeedMigrationNotice>,
}

impl Default for SkillManager {
    fn default() -> Self {
        Self::new()
    }
}

impl SkillManager {
    pub fn new() -> Self {
        Self {
            skills: HashMap::new(),
            candidates: HashMap::new(),
            skills_version: 0,
            seed_migration_notice: None,
        }
    }

    /// Take the one-shot seed-migration notice, if any, for display to the user.
    pub fn take_seed_migration_notice(
        &mut self,
    ) -> Option<crate::migrate_seeded::SeedMigrationNotice> {
        self.seed_migration_notice.take()
    }

    /// Resolve the user skills directory, mirroring the config loader's
    /// config-dir resolution so installed skills land where the loader reads
    /// them. Checked in order: `$AISH_CONFIG_DIR/skills`, then
    /// `$XDG_CONFIG_HOME/aish/skills` (via `dirs::config_dir()`), then
    /// `~/.config/aish/skills`. Shared by the loader (`scan_skill_roots`) and
    /// the install paths (shell `/skill`, AI `skill_install`, `aish skill`
    /// CLI) so they can never disagree.
    pub fn user_skills_root() -> Option<PathBuf> {
        if let Ok(dir) = std::env::var("AISH_CONFIG_DIR") {
            return Some(PathBuf::from(dir).join("skills"));
        }
        if let Some(config_dir) = dirs::config_dir() {
            return Some(config_dir.join("aish").join("skills"));
        }
        dirs::home_dir().map(|h| h.join(".config").join("aish").join("skills"))
    }

    /// Return all configured skill roots in priority order:
    /// USER > CLAUDE > Builtin (embedded packaged skills, materialized to cache).
    ///
    /// Paths that do not exist yet are included: loading skips them, while the
    /// hot-reloader needs them to discover a root created at runtime (for
    /// example the first skill install). Relative roots are resolved against
    /// the working directory when this is called so watcher event paths
    /// (which notify reports as absolute) can be compared with them.
    pub fn scan_skill_roots(&self) -> Vec<(SkillSource, PathBuf)> {
        let mut roots = Vec::new();

        // 1. USER: resolved via user_skills_root() so installs land exactly
        // where the loader reads them (respects $XDG_CONFIG_HOME, matching
        // aish_config::ConfigLoader::default_config_path). Previously this
        // hardcoded ~/.config and diverged from the install paths.
        if let Some(user_root) = Self::user_skills_root() {
            roots.push((SkillSource::User, user_root));
        }

        // 2. CLAUDE: $HOME/.claude/skills
        if let Some(home) = dirs::home_dir() {
            roots.push((SkillSource::Claude, home.join(".claude").join("skills")));
        }

        // 3. Builtin: versioned cache of compile-time embedded skills/
        roots.push((SkillSource::Builtin, crate::builtin::cache_root()));

        roots
            .into_iter()
            .map(|(source, path)| (source, resolve_skill_root(path)))
            .collect()
    }

    /// Load all skills from all sources with priority deduplication.
    ///
    /// Skills from higher-priority sources (listed first) shadow skills with
    /// the same name from lower-priority sources.
    pub fn load_all_skills(&mut self) -> aish_core::Result<()> {
        // Deprecated transitional path — remove with `migrate_seeded` (see
        // CHANGELOG [Unreleased] Deprecated / Notes for releasers).
        #[allow(deprecated)]
        {
            self.seed_migration_notice = crate::migrate_seeded::migrate_legacy_seeded_skills();
        }

        if let Err(err) = crate::builtin::ensure_materialized() {
            tracing::warn!("Failed to materialize embedded builtin skills: {}", err);
        }

        let mut candidates: HashMap<String, Skill> = HashMap::new();

        for (source, root_path) in self.scan_skill_roots() {
            for skill in self.load_skills(source, &root_path)?.skills {
                // Roots can overlap (e.g. AISH_CONFIG_DIR under ~/.claude/skills).
                // Keep the first scan: it carries the higher-priority source.
                candidates.entry(skill.file_path.clone()).or_insert(skill);
            }
        }

        self.candidates = candidates;
        self.rebuild_catalog();
        self.skills_version += 1;
        Ok(())
    }

    /// Load all skills from a specific directory.
    fn load_skills(&self, source: SkillSource, skill_root: &Path) -> aish_core::Result<SkillList> {
        let mut skills = Vec::new();

        if !skill_root.is_dir() {
            return Ok(SkillList {
                source,
                skills,
                root_path: skill_root.to_string_lossy().to_string(),
            });
        }

        // Find all SKILL.md files recursively
        for entry in walk_dir(skill_root) {
            if is_skill_md(&entry) {
                match self.parse_skill_file(source.clone(), &entry) {
                    Ok(skill) => skills.push(skill),
                    Err(e) => {
                        tracing::warn!("Failed to load skill from {:?}: {}", entry, e);
                    }
                }
            }
        }

        Ok(SkillList {
            source,
            skills,
            root_path: skill_root.to_string_lossy().to_string(),
        })
    }

    /// Parse a single SKILL.md file into a [`Skill`].
    ///
    /// The file must start with a YAML frontmatter block delimited by `---`.
    fn parse_skill_file(&self, source: SkillSource, skill_path: &Path) -> aish_core::Result<Skill> {
        // Read through one handle and bind both the bytes and the quarantine
        // state to that handle's file identity. Sampling the path before and
        // after a read is not enough: a reinstall can swap A -> B -> A and
        // restore the original inode while the read in the middle returned B.
        let mut file = std::fs::File::open(skill_path)?;
        let identity = FileIdentity::from_metadata(&file.metadata()?);
        let quarantined_before = Self::is_quarantined_under(skill_path);
        let mut content = String::new();
        file.read_to_string(&mut content)?;

        let handle_after = FileIdentity::from_metadata(&file.metadata()?);
        let path_identity = FileIdentity::of(skill_path)?;
        let quarantined_after = Self::is_quarantined_under(skill_path);
        let path_identity_final = FileIdentity::of(skill_path)?;
        if handle_after != identity
            || path_identity != identity
            || path_identity_final != identity
            || quarantined_before != quarantined_after
        {
            return Err(aish_core::AishError::Skill(format!(
                "Skill file changed while loading ({}); reload deferred to the next filesystem event",
                skill_path.display()
            )));
        }

        let (metadata, body) = parse_skill_metadata(&content)?;
        let skill_content = body.trim();

        let base_dir = skill_path
            .parent()
            .unwrap_or(Path::new("."))
            .to_string_lossy()
            .to_string();

        // Skills imported from the Claude ecosystem often hardcode `~/.claude/skills/<name>`;
        // aish seeds them to `~/.config/aish/skills/<name>` instead. Rewrite both forms to
        // the actual base_dir so script paths resolve correctly regardless of where the
        // skill was loaded from.
        let skill_content = rewrite_skill_paths(skill_content, &metadata.name, &base_dir);

        // Registry-installed skills carry a `.untrusted` sentinel at the
        // skill's top-level dir until reviewed. `load_skills` walks the tree
        // recursively, so a skill may ship nested SKILL.md files in
        // subdirectories; those inherit the top-level quarantine. Walk up the
        // ancestors so a nested `my-skill/sub/SKILL.md` is also quarantined
        // when `my-skill/.untrusted` exists (otherwise it would load as
        // trusted and bypass the review gate). Markers can only ever exist
        // inside a skill dir (validate_install_slug rejects empty/traversal
        // slugs), so this never over-quarantines unrelated skills.
        let quarantined = quarantined_after;

        Ok(Skill {
            metadata,
            content: skill_content,
            source,
            file_path: skill_path.to_string_lossy().to_string(),
            base_dir,
            quarantined,
        })
    }

    /// True if the skill at `skill_path` lives under a directory carrying the
    /// `.untrusted` quarantine marker. Walks up from the file's parent so
    /// nested SKILL.md files (under an untrusted skill's top-level dir) are
    /// caught too.
    fn is_quarantined_under(skill_path: &Path) -> bool {
        let mut dir = match skill_path.parent() {
            Some(d) => d,
            None => return false,
        };
        loop {
            if dir.join(UNTRUSTED_MARKER).exists() {
                return true;
            }
            dir = match dir.parent() {
                Some(p) => p,
                None => return false,
            };
        }
    }

    /// Look up a skill by name.
    pub fn get_skill(&self, name: &str) -> Option<&Skill> {
        self.skills.get(name)
    }

    /// Return references to all loaded skills in stable name order.
    ///
    /// Context injection and tool prompts depend on this order being
    /// deterministic across restarts and hot reloads; `HashMap` iteration
    /// order is not, so the catalog is sorted on every read.
    pub fn list_skills(&self) -> Vec<&Skill> {
        let mut skills: Vec<&Skill> = self.skills.values().collect();
        skills.sort_by(|a, b| a.metadata.name.cmp(&b.metadata.name));
        skills
    }

    /// Return the current version counter (bumped on each reload).
    pub fn skills_version(&self) -> u64 {
        self.skills_version
    }

    /// Return all configured skill root directories, including ones that do
    /// not exist yet.
    pub fn get_skill_dirs(&self) -> Vec<PathBuf> {
        self.scan_skill_roots()
            .into_iter()
            .map(|(_, p)| p)
            .collect()
    }

    /// Find a skill by its file path.
    pub fn get_skill_by_path(&self, path: &Path) -> Option<&Skill> {
        self.candidates.get(&path.to_string_lossy().to_string())
    }

    /// Find a skill name by its file path.
    pub fn find_skill_name_by_path(&self, path: &Path) -> Option<String> {
        self.candidates
            .get(&path.to_string_lossy().to_string())
            .map(|skill| skill.metadata.name.clone())
    }

    /// Reload a single skill from its file path.
    ///
    /// The candidate is keyed by file path, so a renamed `SKILL.md` replaces
    /// the old entry owned by that file instead of leaving both names
    /// callable. On parse failure the old entry is kept and the error is
    /// returned.
    pub fn reload_skill(&mut self, path: &Path) -> aish_core::Result<()> {
        let source = self.source_for_path(path);
        self.reload_skill_from_source(source, path)
    }

    fn reload_skill_from_source(
        &mut self,
        source: SkillSource,
        path: &Path,
    ) -> aish_core::Result<()> {
        let skill = self.parse_skill_file(source, path)?;
        let name = skill.metadata.name.clone();
        tracing::info!("Reloaded skill '{}' from {:?}", name, path);
        self.candidates.insert(skill.file_path.clone(), skill);
        self.rebuild_catalog();
        self.skills_version += 1;
        Ok(())
    }

    /// Remove the skill file at `path` from the live catalog.
    ///
    /// Recomputes the winning candidate so deleting a shadowing skill restores
    /// the next source in priority order. Returns the removed skill's name.
    pub fn remove_skill_by_path(&mut self, path: &Path) -> Option<String> {
        let path_str = path.to_string_lossy().to_string();
        let removed = self.candidates.remove(&path_str)?;
        let name = removed.metadata.name;
        tracing::info!("Removed skill '{}' from cache", name);
        self.rebuild_catalog();
        self.skills_version += 1;
        Some(name)
    }

    /// Remove every candidate for a skill name from the cache.
    ///
    /// Returns `true` if any candidate was present and removed.
    pub fn remove_skill(&mut self, name: &str) -> bool {
        let before = self.candidates.len();
        self.candidates
            .retain(|_, skill| skill.metadata.name != name);
        if self.candidates.len() == before {
            return false;
        }
        tracing::info!("Removed skill '{}' from cache", name);
        self.rebuild_catalog();
        self.skills_version += 1;
        true
    }

    /// Re-read every `SKILL.md` under `dir`, replacing candidates previously
    /// owned by that subtree.
    ///
    /// Used when a directory is renamed or removed (for example a failed
    /// registry reinstall rolling its stash back), which does not produce a
    /// `SKILL.md` event of its own.
    pub fn resync_dir(&mut self, dir: &Path) -> Vec<String> {
        let mut affected = Vec::new();
        let stale: Vec<String> = self
            .candidates
            .keys()
            .filter(|path| {
                Path::new(path.as_str()).starts_with(dir) && !Path::new(path.as_str()).is_file()
            })
            .cloned()
            .collect();
        for path in stale {
            if let Some(skill) = self.candidates.remove(&path) {
                affected.push(skill.metadata.name);
            }
        }
        if dir.is_dir() {
            for entry in walk_dir(dir) {
                if !is_skill_md(&entry) {
                    continue;
                }
                let source = self.source_for_path(&entry);
                match self.parse_skill_file(source, &entry) {
                    Ok(skill) => {
                        affected.push(skill.metadata.name.clone());
                        self.candidates.insert(skill.file_path.clone(), skill);
                    }
                    Err(e) => {
                        tracing::warn!("Failed to reload skill {:?}: {}", entry, e);
                    }
                }
            }
        }
        affected.sort();
        affected.dedup();
        if !affected.is_empty() {
            self.rebuild_catalog();
            self.skills_version += 1;
        }
        affected
    }

    /// Recompute the live catalog from all known candidates.
    ///
    /// Precedence matches startup loading: higher-priority sources shadow
    /// lower-priority ones (`User > Claude > Builtin`), and within one source
    /// the lexicographically first path wins, the same order `walk_dir` loads
    /// them in. A trusted candidate wins over a quarantined one, so an
    /// unreviewed registry install cannot hide a trusted skill of the same
    /// name.
    fn rebuild_catalog(&mut self) {
        let mut ordered: Vec<&Skill> = self.candidates.values().collect();
        ordered.sort_by(|a, b| {
            source_priority(&a.source)
                .cmp(&source_priority(&b.source))
                .then_with(|| a.file_path.cmp(&b.file_path))
        });
        let mut winners: HashMap<String, Skill> = HashMap::new();
        let mut quarantined: HashMap<String, Skill> = HashMap::new();
        for skill in ordered {
            let target = if skill.quarantined {
                &mut quarantined
            } else {
                &mut winners
            };
            target
                .entry(skill.metadata.name.clone())
                .or_insert_with(|| skill.clone());
        }
        for (name, skill) in quarantined {
            winners.entry(name).or_insert(skill);
        }
        self.skills = winners;
    }

    /// Try to determine which [`SkillSource`] owns the given path.
    fn source_for_path(&self, path: &Path) -> SkillSource {
        let roots = self.scan_skill_roots();
        for (source, root) in &roots {
            if path.starts_with(root) {
                return source.clone();
            }
        }
        // Default to User if we cannot determine the source.
        SkillSource::User
    }
}

/// Resolve a possibly relative configured skill root against the current
/// working directory without canonicalizing it, so not-yet-created roots stay
/// valid and match absolute event paths reported by notify.
pub(crate) fn resolve_skill_root(path: PathBuf) -> PathBuf {
    if path.is_absolute() {
        path
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(&path))
            .unwrap_or(path)
    }
}

fn source_priority(source: &SkillSource) -> u8 {
    match source {
        SkillSource::Local | SkillSource::User => 0,
        SkillSource::Claude => 1,
        SkillSource::Builtin => 2,
    }
}

/// Parse a SKILL.md document: extract the YAML frontmatter, deserialize it
/// into [`SkillMetadata`], and enforce the loader's invariants. Returns the
/// parsed metadata and the document body (the content after the frontmatter
/// block, not yet trimmed).
///
/// This is the single source of truth for "would the loader accept this file":
/// [`SkillManager::parse_skill_file`], the registry installer, and the verifier
/// all route through it, so install/verify-time validation can never drift from
/// load-time validation. A skill that fails this (e.g. one that declares
/// `context: subagent`/`fork` without an `agent`) is rejected here rather than
/// landing on disk only to be rejected on every hot-reload.
pub fn parse_skill_metadata(content: &str) -> aish_core::Result<(SkillMetadata, &str)> {
    let re = regex::Regex::new(FRONTMATTER_REGEX)
        .map_err(|e| aish_core::AishError::Skill(format!("Invalid frontmatter regex: {}", e)))?;
    let caps = re.captures(content).ok_or_else(|| {
        aish_core::AishError::Skill(
            "Invalid skill file format: must start with YAML frontmatter".into(),
        )
    })?;
    let frontmatter_yaml = caps.get(1).unwrap().as_str();
    let body = &content[caps.get(0).unwrap().end()..];
    let metadata: SkillMetadata = serde_yaml::from_str(frontmatter_yaml)
        .map_err(|e| aish_core::AishError::Skill(format!("Invalid YAML frontmatter: {}", e)))?;
    if metadata.context == crate::SkillExecutionContext::SubAgent
        && metadata.agent.as_deref().is_none_or(str::is_empty)
    {
        return Err(aish_core::AishError::Skill(format!(
            "Skill '{}' uses context=subagent but does not declare an agent",
            metadata.name
        )));
    }
    Ok((metadata, body))
}

fn is_skill_md(path: &Path) -> bool {
    path.file_name()
        .map(|name| name.to_string_lossy().eq_ignore_ascii_case("SKILL.md"))
        .unwrap_or(false)
}

/// Walk a directory recursively, following symlinks while detecting cycles.
fn walk_dir(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut visited: std::collections::HashSet<(u64, u64)> = std::collections::HashSet::new();

    fn walk(
        dir: &Path,
        files: &mut Vec<PathBuf>,
        visited: &mut std::collections::HashSet<(u64, u64)>,
    ) {
        // Follow symlinks and guard against cycles
        if let Ok(metadata) = std::fs::symlink_metadata(dir) {
            if metadata.is_symlink() {
                if let Ok(real) = std::fs::canonicalize(dir) {
                    if let Ok(stat) = std::fs::metadata(&real) {
                        let key = (stat.dev(), stat.ino());
                        if visited.contains(&key) {
                            return;
                        }
                        visited.insert(key);
                    }
                }
            }
        }

        let entries = match std::fs::read_dir(dir) {
            Ok(e) => e,
            Err(_) => return,
        };

        for entry in entries.flatten() {
            let path = entry.path();
            if let Ok(file_type) = entry.file_type() {
                if file_type.is_dir() {
                    // Skip .git directories
                    if path.file_name().map(|n| n == ".git").unwrap_or(false) {
                        continue;
                    }
                    walk(&path, files, visited);
                } else if file_type.is_file() {
                    files.push(path);
                }
            }
        }
    }

    walk(dir, &mut files, &mut visited);
    files.sort();
    files
}

/// Rewrite hardcoded skill paths in SKILL.md content to the actual base_dir.
///
/// Many skills imported from the Claude ecosystem reference their own scripts as
/// `~/.claude/skills/<name>/scripts/...`. aish loads the same skill from a different
/// location (`~/.config/aish/skills/<name>`),
/// so without rewriting, LLM-driven `bash` calls would hit non-existent paths. Both
/// `~/.claude/skills/<name>` and `~/.config/aish/skills/<name>` forms are replaced
/// with the absolute base_dir, preserving any sub-path that follows.
///
/// Replacement is boundary-aware: a pattern only matches when followed by `/`,
/// end-of-string, or a non-identifier character (i.e. not `[A-Za-z0-9_-]`). This
/// prevents `~/.claude/skills/deploy` from corrupting `~/.claude/skills/deploy-helper`.
fn rewrite_skill_paths(content: &str, skill_name: &str, base_dir: &str) -> String {
    let patterns = [
        format!("~/.claude/skills/{}", skill_name),
        format!("~/.config/aish/skills/{}", skill_name),
        format!("$HOME/.claude/skills/{}", skill_name),
        format!("$HOME/.config/aish/skills/{}", skill_name),
    ];
    let mut result = content.to_string();
    for p in patterns {
        result = replace_path_prefix(&result, &p, base_dir);
    }
    result
}

/// Replace `needle` with `replacement` in `haystack`, but only when the match is
/// followed by a path boundary (`/`, end-of-string, or any char that is not
/// alphanumeric, `_`, or `-`). Without this guard, `String::replace` would treat
/// `~/.claude/skills/deploy` as a prefix of `~/.claude/skills/deploy-helper`.
fn replace_path_prefix(haystack: &str, needle: &str, replacement: &str) -> String {
    let mut out = String::with_capacity(haystack.len());
    let mut rest = haystack;
    while let Some(idx) = rest.find(needle) {
        let after = &rest[idx + needle.len()..];
        let is_boundary = after
            .chars()
            .next()
            .map(|c| !c.is_alphanumeric() && c != '_' && c != '-')
            .unwrap_or(true);
        out.push_str(&rest[..idx]);
        if is_boundary {
            out.push_str(replacement);
        } else {
            out.push_str(needle);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}

/// Mark a skill directory trusted (`trusted = true` removes the `.untrusted`
/// sentinel so the loader injects it into AI context) or untrusted
/// (`trusted = false` writes the sentinel). Returns whether the marker state
/// actually changed. Removing/adding the sentinel is picked up by hot-reload.
pub fn set_skill_trusted(skill_dir: &Path, trusted: bool) -> std::io::Result<bool> {
    let marker = skill_dir.join(UNTRUSTED_MARKER);
    let exists = marker.exists();
    if trusted && exists {
        std::fs::remove_file(&marker)?;
        Ok(true)
    } else if !trusted && !exists {
        std::fs::write(&marker, b"untrusted: pending security review\n")?;
        Ok(true)
    } else {
        Ok(false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reload_rejects_subagent_skill_without_agent() {
        let dir = tempfile::tempdir().expect("temp dir");
        let path = dir.path().join("SKILL.md");
        std::fs::write(
            &path,
            "---\nname: broken\ndescription: Broken isolated skill\ncontext: subagent\n---\nDo work\n",
        )
        .expect("write skill");
        let mut manager = SkillManager::new();

        let error = manager
            .reload_skill(&path)
            .expect_err("subagent skill without agent must be rejected");

        assert!(error.to_string().contains("agent"));
        assert!(manager.get_skill("broken").is_none());
    }

    #[test]
    fn packaged_system_lag_skill_uses_read_only_troubleshoot_subagent() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../skills/diagnose_system_lag/SKILL.md");
        let manager = SkillManager::new();

        let skill = manager
            .parse_skill_file(SkillSource::Builtin, &path)
            .expect("packaged system lag skill should parse");

        assert_eq!(
            skill.metadata.context,
            crate::SkillExecutionContext::SubAgent
        );
        assert_eq!(skill.metadata.agent.as_deref(), Some("troubleshoot"));
        assert_eq!(
            skill.metadata.allowed_tools,
            Some(vec![
                "bash".to_string(),
                "read_file".to_string(),
                "grep".to_string(),
                "glob".to_string(),
            ])
        );
    }

    #[test]
    fn load_all_skills_includes_embedded_builtins() {
        let _guard = crate::builtin::test_env_lock();

        let dir = tempfile::tempdir().expect("temp dir");
        let config_dir = dir.path().join("config");
        let builtin_dir = dir.path().join("builtin");
        std::fs::create_dir_all(&config_dir).expect("config dir");
        std::env::set_var("AISH_BUILTIN_SKILLS_CACHE", &builtin_dir);
        std::env::set_var("AISH_CONFIG_DIR", &config_dir);

        let mut manager = SkillManager::new();
        manager
            .load_all_skills()
            .expect("load skills with embedded builtins");

        let skill = manager
            .get_skill("diagnose_system_lag")
            .expect("embedded diagnose_system_lag must load");
        assert_eq!(skill.source, SkillSource::Builtin);
        assert!(
            Path::new(&skill.base_dir).join("SKILL.md").is_file(),
            "builtin skill base_dir must point at materialized files"
        );

        std::env::remove_var("AISH_BUILTIN_SKILLS_CACHE");
        std::env::remove_var("AISH_CONFIG_DIR");
    }

    #[test]
    fn reload_preserves_source_precedence_and_restores_the_next_candidate() {
        let dir = tempfile::tempdir().expect("temp dir");
        let user_path = dir.path().join("user/demo/SKILL.md");
        let claude_path = dir.path().join("claude/demo/SKILL.md");
        write_test_skill(&user_path, "demo", "user");
        write_test_skill(&claude_path, "demo", "claude");
        let mut manager = SkillManager::new();
        manager
            .reload_skill_from_source(SkillSource::User, &user_path)
            .expect("user load");
        manager
            .reload_skill_from_source(SkillSource::Claude, &claude_path)
            .expect("claude load");

        assert_eq!(
            manager.get_skill("demo").expect("skill").source,
            SkillSource::User
        );

        // A quarantined higher-priority install must not hide the trusted one.
        let user_marker = user_path.parent().expect("user dir").join(UNTRUSTED_MARKER);
        std::fs::write(&user_marker, b"untrusted").expect("marker");
        manager
            .reload_skill_from_source(SkillSource::User, &user_path)
            .expect("quarantined user reload");
        assert_eq!(
            manager.get_skill("demo").expect("skill").source,
            SkillSource::Claude
        );
        std::fs::remove_file(&user_marker).expect("trust user");
        manager
            .reload_skill_from_source(SkillSource::User, &user_path)
            .expect("trusted user reload");
        assert_eq!(
            manager.get_skill("demo").expect("skill").source,
            SkillSource::User
        );

        // A change to the shadowed lower-priority file must not take over.
        write_test_skill(&claude_path, "demo", "claude-updated");
        manager
            .reload_skill_from_source(SkillSource::Claude, &claude_path)
            .expect("claude reload");
        let winner = manager.get_skill("demo").expect("skill");
        assert_eq!(winner.source, SkillSource::User);
        assert_eq!(winner.metadata.description, "user");

        // Deleting the shadowed lower-priority file leaves the winner alone.
        std::fs::remove_file(&claude_path).expect("remove claude");
        assert_eq!(
            manager.remove_skill_by_path(&claude_path),
            Some("demo".into())
        );
        assert_eq!(
            manager.get_skill("demo").expect("skill").source,
            SkillSource::User
        );

        // Recreate the lower candidate, then delete the winner: the surviving
        // Claude candidate must become visible again.
        write_test_skill(&claude_path, "demo", "claude");
        manager
            .reload_skill_from_source(SkillSource::Claude, &claude_path)
            .expect("claude reload");
        std::fs::remove_file(&user_path).expect("remove user");
        assert_eq!(
            manager.remove_skill_by_path(&user_path),
            Some("demo".into())
        );
        let restored = manager.get_skill("demo").expect("restored claude skill");
        assert_eq!(restored.source, SkillSource::Claude);
        assert_eq!(restored.metadata.description, "claude");

        // Deleting the last candidate removes the name entirely.
        std::fs::remove_file(&claude_path).expect("remove claude");
        assert_eq!(
            manager.remove_skill_by_path(&claude_path),
            Some("demo".into())
        );
        assert!(manager.get_skill("demo").is_none());

        // Renaming a SKILL.md retires the old name owned by that path.
        write_test_skill(&user_path, "before-rename", "old");
        manager
            .reload_skill_from_source(SkillSource::User, &user_path)
            .expect("load before rename");
        write_test_skill(&user_path, "after-rename", "new");
        manager
            .reload_skill_from_source(SkillSource::User, &user_path)
            .expect("rename reload");
        assert!(manager.get_skill("before-rename").is_none());
        assert_eq!(
            manager
                .get_skill("after-rename")
                .expect("renamed skill")
                .metadata
                .description,
            "new"
        );
    }

    #[test]
    fn list_skills_is_sorted_by_name_after_reloads() {
        let dir = tempfile::tempdir().expect("temp dir");
        let mut manager = SkillManager::new();
        for (folder, name, description) in [
            ("z", "zeta", "last"),
            ("a", "alpha", "first"),
            ("m", "middle", "middle"),
        ] {
            let path = dir.path().join(folder).join("SKILL.md");
            write_test_skill(&path, name, description);
            manager.reload_skill(&path).expect("load skill");
        }

        let names: Vec<&str> = manager
            .list_skills()
            .iter()
            .map(|s| s.metadata.name.as_str())
            .collect();
        assert_eq!(names, vec!["alpha", "middle", "zeta"]);

        // A reload rebuilds the winning catalog; its sort order must stay stable.
        let beta_path = dir.path().join("b").join("SKILL.md");
        write_test_skill(&beta_path, "beta", "inserted");
        manager.reload_skill(&beta_path).expect("reload beta");
        let names: Vec<&str> = manager
            .list_skills()
            .iter()
            .map(|s| s.metadata.name.as_str())
            .collect();
        assert_eq!(names, vec!["alpha", "beta", "middle", "zeta"]);
    }

    fn write_test_skill(path: &Path, name: &str, description: &str) {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).expect("skill dir");
        }
        std::fs::write(
            path,
            format!("---\nname: {name}\ndescription: {description}\n---\nbody\n"),
        )
        .expect("write skill");
    }

    #[test]
    fn rewrite_replaces_claude_path() {
        let content = "Run `bash ~/.claude/skills/my-skill/scripts/x.sh`";
        let rewritten = rewrite_skill_paths(content, "my-skill", "/abs/path");
        assert_eq!(rewritten, "Run `bash /abs/path/scripts/x.sh`");
    }

    #[test]
    fn rewrite_replaces_aish_path() {
        let content = "See ~/.config/aish/skills/my-skill/README.md";
        let rewritten = rewrite_skill_paths(content, "my-skill", "/abs/path");
        assert_eq!(rewritten, "See /abs/path/README.md");
    }

    #[test]
    fn rewrite_does_not_touch_other_skills() {
        let content = "Refers to ~/.claude/skills/other-skill/x.sh";
        let rewritten = rewrite_skill_paths(content, "my-skill", "/abs/path");
        assert_eq!(rewritten, content, "other-skill path must be left alone");
    }

    #[test]
    fn rewrite_handles_home_env_form() {
        let content = "bash $HOME/.claude/skills/my-skill/scripts/y.sh";
        let rewritten = rewrite_skill_paths(content, "my-skill", "/abs/path");
        assert_eq!(rewritten, "bash /abs/path/scripts/y.sh");
    }

    #[test]
    fn rewrite_does_not_match_prefixed_skill_names() {
        // `deploy` must not be treated as a prefix of `deploy-helper`.
        let content = "bash ~/.claude/skills/deploy-helper/scripts/x.sh";
        let rewritten = rewrite_skill_paths(content, "deploy", "/abs/path");
        assert_eq!(rewritten, content, "deploy-helper must not be touched");
    }

    #[test]
    fn rewrite_matches_bare_skill_at_end_of_string() {
        let content = "Installed at ~/.claude/skills/my-skill";
        let rewritten = rewrite_skill_paths(content, "my-skill", "/abs/path");
        assert_eq!(rewritten, "Installed at /abs/path");
    }

    #[test]
    fn quarantined_skill_detected_via_untrusted_marker() {
        let dir = tempfile::tempdir().expect("temp dir");
        let skill_dir = dir.path().join("my-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: my-skill\ndescription: test\n---\nbody",
        )
        .unwrap();
        std::fs::write(skill_dir.join(UNTRUSTED_MARKER), b"untrusted").unwrap();

        let manager = SkillManager::new();
        let skill = manager
            .parse_skill_file(SkillSource::User, &skill_dir.join("SKILL.md"))
            .expect("skill should parse");
        assert!(
            skill.quarantined,
            "skill with .untrusted marker must be quarantined"
        );

        // Trusting removes the marker -> no longer quarantined.
        assert!(set_skill_trusted(&skill_dir, true).unwrap());
        let trusted = manager
            .parse_skill_file(SkillSource::User, &skill_dir.join("SKILL.md"))
            .unwrap();
        assert!(
            !trusted.quarantined,
            "after trust, skill is not quarantined"
        );

        // Re-quarantine writes the marker back.
        assert!(set_skill_trusted(&skill_dir, false).unwrap());
        assert!(skill_dir.join(UNTRUSTED_MARKER).exists());
    }

    #[test]
    fn nested_skill_md_inherits_top_level_quarantine() {
        // A registry skill ships a nested SKILL.md in a subdir. The marker
        // lives at the skill's top-level dir, so the nested file must also be
        // treated as quarantined — otherwise it loads as trusted and bypasses
        // the review gate.
        let dir = tempfile::tempdir().expect("temp dir");
        let skill_dir = dir.path().join("my-skill");
        let nested_dir = skill_dir.join("sub");
        std::fs::create_dir_all(&nested_dir).unwrap();
        std::fs::write(
            skill_dir.join(UNTRUSTED_MARKER),
            b"untrusted: pending review",
        )
        .unwrap();
        std::fs::write(
            nested_dir.join("SKILL.md"),
            "---\nname: nested\ndescription: test\n---\nbody",
        )
        .unwrap();

        let manager = SkillManager::new();
        let skill = manager
            .parse_skill_file(SkillSource::User, &nested_dir.join("SKILL.md"))
            .expect("nested skill should parse");
        assert!(
            skill.quarantined,
            "nested SKILL.md under an untrusted skill must be quarantined"
        );
    }
    #[test]
    fn parse_skill_metadata_rejects_fork_without_agent() {
        // The docker-best-practices bug: `context: fork` aliases to SubAgent,
        // which requires a named agent. The shared parse must reject it so the
        // installer and verifier reject it too.
        let content = "---\nname: docker\ndescription: d\ncontext: fork\n---\nbody\n";
        let err = parse_skill_metadata(content).expect_err("fork without agent must fail");
        assert!(err.to_string().contains("agent"), "got: {err}");
    }

    #[test]
    fn parse_skill_metadata_accepts_subagent_with_agent_and_returns_body() {
        let content = "---\nname: diag\ndescription: d\ncontext: subagent\nagent: troubleshoot\n---\n## Body\n";
        let (metadata, body) =
            parse_skill_metadata(content).expect("valid subagent skill must parse");
        assert_eq!(metadata.name, "diag");
        assert_eq!(metadata.agent.as_deref(), Some("troubleshoot"));
        assert!(body.trim_start().starts_with("## Body"));
    }

    #[test]
    fn parse_skill_metadata_rejects_missing_frontmatter() {
        let err = parse_skill_metadata("no frontmatter here at all")
            .expect_err("must require frontmatter");
        assert!(err.to_string().contains("frontmatter"), "got: {err}");
    }
}
