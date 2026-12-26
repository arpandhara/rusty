//! Semantic diff layer (`--semantic`).
//!
//! Parses both sides of every changed source file with the knowledge graph's
//! language adapters, reports which definitions were added, removed, or
//! modified, and annotates each hunk with the definitions that own its changed
//! lines. When the graph store is available, direct callers of modified
//! definitions are attached as caller impact.
//!
//! With the `knowledge-graph` feature compiled out this module degrades to a
//! no-op and rejects `--semantic`.

#[cfg(feature = "knowledge-graph")]
mod imp {
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    use kg::{BlastRadiusOptions, LanguageRegistry, NodeKind};

    use crate::diff::ir::{
        CallerRef, FileDiff, Hunk, HunkSymbols, LineType, SemanticFileDiff, SymbolChange,
        SymbolChangeType,
    };

    /// Wrapper around the parser registry so the public API is identical when
    /// the feature is off.
    pub struct Registry(LanguageRegistry);

    /// Build the parser registry once per diff run.
    pub fn registry() -> Option<Registry> {
        LanguageRegistry::new().ok().map(Registry)
    }

    /// `--semantic` is available in every build of the default feature set.
    pub fn ensure_available(_requested: bool) -> anyhow::Result<()> {
        Ok(())
    }

    struct ParsedSymbol {
        uri: String,
        name: String,
        qualified_name: String,
        kind: NodeKind,
        start: u32,
        end: u32,
        signature: Option<String>,
        body: String,
    }

    impl ParsedSymbol {
        /// Identity across a rename: kind + scope/name, without the file path.
        fn key(&self) -> String {
            format!("{}::{}", self.kind.as_str(), self.qualified_name)
        }

        fn change_type(&self, other: &ParsedSymbol) -> Option<SymbolChangeType> {
            if self.body != other.body || self.signature != other.signature {
                Some(SymbolChangeType::Modified)
            } else {
                None
            }
        }

        fn to_change(&self, change: SymbolChangeType, old: Option<&ParsedSymbol>) -> SymbolChange {
            let (old_start, old_end, new_start, new_end) = match change {
                SymbolChangeType::Added => (None, None, Some(self.start), Some(self.end)),
                SymbolChangeType::Removed => (Some(self.start), Some(self.end), None, None),
                SymbolChangeType::Modified => {
                    let old = old.expect("modified symbol has an old side");
                    (
                        Some(old.start),
                        Some(old.end),
                        Some(self.start),
                        Some(self.end),
                    )
                }
            };
            SymbolChange {
                name: self.name.clone(),
                qualified_name: self.qualified_name.clone(),
                uri: Some(self.uri.clone()),
                kind: self.kind.as_str().to_string(),
                change,
                old_start,
                old_end,
                new_start,
                new_end,
                signature: self.signature.clone(),
                callers: Vec::new(),
            }
        }
    }

    fn parse_symbols(
        registry: &Registry,
        repo_name: &str,
        path: &str,
        source: &str,
    ) -> BTreeMap<String, ParsedSymbol> {
        let Some(adapter) = registry.0.adapter_for_path(path) else {
            return BTreeMap::new();
        };
        let Ok(parsed) = adapter.parse_file(repo_name, path, source) else {
            return BTreeMap::new();
        };

        let mut symbols = BTreeMap::new();
        for node in parsed.nodes {
            if node.kind().is_container() {
                continue;
            }
            let Ok(uri) = node.uri().parse() else {
                continue;
            };
            let qualified_name = match uri.scope.as_deref() {
                Some(scope) => format!("{scope}::{}", uri.name),
                None => uri.name.clone(),
            };
            let span = node.span();
            let start = span.byte_start().min(source.len());
            let end = span.byte_end().min(source.len());
            let body = source.get(start..end).unwrap_or("").to_string();
            let symbol = ParsedSymbol {
                uri: node.uri().as_str().to_string(),
                name: node.name().to_string(),
                qualified_name,
                kind: node.kind(),
                start: span.start_line(),
                end: span.end_line(),
                signature: node.signature().map(str::to_string),
                body,
            };
            symbols.insert(symbol.key(), symbol);
        }
        symbols
    }

    /// Parse both sides and produce symbol changes plus per-hunk ownership.
    pub fn annotate(
        registry: &Registry,
        path: &str,
        old_path: &str,
        old_source: Option<&[u8]>,
        new_source: Option<&[u8]>,
        hunks: &[Hunk],
        repo_name: &str,
    ) -> Option<SemanticFileDiff> {
        let old_text = old_source.and_then(|b| std::str::from_utf8(b).ok());
        let new_text = new_source.and_then(|b| std::str::from_utf8(b).ok());
        if old_text.is_none() && new_text.is_none() {
            return None;
        }

        let old_symbols = old_text
            .map(|s| parse_symbols(registry, repo_name, old_path, s))
            .unwrap_or_default();
        let new_symbols = new_text
            .map(|s| parse_symbols(registry, repo_name, path, s))
            .unwrap_or_default();

        if old_symbols.is_empty() && new_symbols.is_empty() {
            return None;
        }

        let mut changes: Vec<SymbolChange> = Vec::new();
        for (key, new) in &new_symbols {
            match old_symbols.get(key) {
                None => changes.push(new.to_change(SymbolChangeType::Added, None)),
                Some(old) => {
                    if let Some(kind) = new.change_type(old) {
                        changes.push(new.to_change(kind, Some(old)));
                    }
                }
            }
        }
        for (key, old) in &old_symbols {
            if !new_symbols.contains_key(key) {
                // For removed symbols the old side is the one still in the graph.
                let mut change = old.to_change(SymbolChangeType::Removed, None);
                change.signature = old.signature.clone();
                changes.push(change);
            }
        }
        changes.sort_by(|a, b| {
            a.qualified_name
                .cmp(&b.qualified_name)
                .then_with(|| a.kind.cmp(&b.kind))
        });

        // Map each hunk's *changed* lines to the definitions that contain them.
        let mut hunk_symbols: Vec<HunkSymbols> = Vec::new();
        for (index, hunk) in hunks.iter().enumerate() {
            let old_changed: Vec<u32> = hunk
                .lines
                .iter()
                .filter(|line| line.r#type == LineType::Delete)
                .filter_map(|line| line.old_lineno)
                .map(|n| n as u32)
                .collect();
            let new_changed: Vec<u32> = hunk
                .lines
                .iter()
                .filter(|line| line.r#type == LineType::Add)
                .filter_map(|line| line.new_lineno)
                .map(|n| n as u32)
                .collect();

            let mut names: BTreeSet<String> = BTreeSet::new();
            for symbol in old_symbols.values() {
                if old_changed
                    .iter()
                    .any(|line| *line >= symbol.start && *line <= symbol.end)
                {
                    names.insert(symbol.qualified_name.clone());
                }
            }
            for symbol in new_symbols.values() {
                if new_changed
                    .iter()
                    .any(|line| *line >= symbol.start && *line <= symbol.end)
                {
                    names.insert(symbol.qualified_name.clone());
                }
            }

            if !names.is_empty() {
                hunk_symbols.push(HunkSymbols {
                    hunk: index,
                    symbols: names.into_iter().collect(),
                });
            }
        }

        let semantic = SemanticFileDiff {
            symbols: changes,
            hunk_symbols,
        };
        (!semantic.is_empty()).then_some(semantic)
    }

    /// Attach direct callers to modified symbols using the graph store.
    ///
    /// Degrades silently when the graph is absent, stale, or the symbol cannot
    /// be resolved; semantic line data is still useful on its own.
    pub fn attach_callers(repo_path: &Path, base_tree: &str, files: &mut [FileDiff]) {
        let Some((status, Some(engine))) =
            crate::codegraph::status_report(repo_path).ok().flatten()
        else {
            return;
        };
        // Callers describe the pre-change tree. Never substitute today's
        // callers for an unrelated historical base or a partial snapshot.
        if status.stale
            || !status
                .last_commit
                .as_deref()
                .and_then(|id| crate::commit::get_commit(repo_path, id).ok())
                .is_some_and(|commit| commit.tree == base_tree)
        {
            return;
        }
        let query = engine.query();
        let opts = BlastRadiusOptions {
            max_depth: 1,
            max_nodes: 200,
            include_structural: false,
        };

        for file in files {
            let Some(semantic) = file.semantic.as_mut() else {
                continue;
            };
            for symbol in &mut semantic.symbols {
                if symbol.change != SymbolChangeType::Modified {
                    continue;
                }
                let Some(uri) = symbol.uri.as_deref() else {
                    continue;
                };
                let report = query
                    .blast_radius(uri, opts.clone())
                    .or_else(|_| query.blast_radius(&symbol.qualified_name, opts.clone()));
                let Ok(report) = report else {
                    continue;
                };
                symbol.callers = report
                    .direct_callers
                    .iter()
                    .map(|caller| CallerRef {
                        name: caller.name.clone(),
                        qualified_name: caller.qualified_name.clone(),
                        file_path: caller.file_path.clone(),
                        start_line: caller.start_line,
                    })
                    .collect();
            }
        }
    }
}

#[cfg(not(feature = "knowledge-graph"))]
mod imp {
    use std::path::Path;

    use crate::diff::ir::{FileDiff, Hunk, SemanticFileDiff};

    /// Placeholder so the diff pipeline type-checks without the feature.
    pub struct Registry;

    pub fn registry() -> Option<Registry> {
        None
    }

    pub fn ensure_available(requested: bool) -> anyhow::Result<()> {
        if requested {
            anyhow::bail!(
                "`--semantic` requires a build with the `knowledge-graph` feature \
                 (try `cargo build --features knowledge-graph`)"
            );
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn annotate(
        _registry: &Registry,
        _path: &str,
        _old_path: &str,
        _old_source: Option<&[u8]>,
        _new_source: Option<&[u8]>,
        _hunks: &[Hunk],
        _repo_name: &str,
    ) -> Option<SemanticFileDiff> {
        None
    }

    pub fn attach_callers(_repo_path: &Path, _base_tree: &str, _files: &mut [FileDiff]) {}
}

#[allow(unused_imports)]
pub use imp::{Registry, annotate, attach_callers, ensure_available, registry};

#[cfg(all(test, feature = "knowledge-graph"))]
mod tests {
    use super::*;
    use crate::diff::differ::{DiffAlgorithm, resolve};
    use crate::diff::ir::{FileStatus, Hunk};

    fn hunks_for(old: &str, new: &str) -> Vec<Hunk> {
        let old_lines: Vec<&str> = old.split('\n').collect();
        let new_lines: Vec<&str> = new.split('\n').collect();
        let ops = resolve(DiffAlgorithm::Myers).diff(&old_lines, &new_lines);
        crate::diff::differ::ops_to_file_diff(
            "lib.rs",
            &old_lines,
            &new_lines,
            &ops,
            3,
            None,
            None,
            FileStatus::Modified,
        )
        .hunks
    }

    fn annotate_sources(old: &str, new: &str) -> Option<crate::diff::ir::SemanticFileDiff> {
        let registry = registry().expect("kg language registry");
        let hunks = hunks_for(old, new);
        annotate(
            &registry,
            "lib.rs",
            "lib.rs",
            Some(old.as_bytes()),
            Some(new.as_bytes()),
            &hunks,
            "repo",
        )
    }

    #[test]
    fn reports_modified_function_and_owns_hunk() {
        let old = "pub fn kept() {}\npub fn changed() {\n    one();\n}\n";
        let new = "pub fn kept() {}\npub fn changed() {\n    two();\n}\n";
        let semantic = annotate_sources(old, new).expect("semantic diff");

        let changed = semantic
            .symbols
            .iter()
            .find(|s| s.name == "changed")
            .expect("changed symbol");
        assert_eq!(changed.change, crate::diff::ir::SymbolChangeType::Modified);
        assert_eq!(changed.kind, "function");
        assert!(changed.uri.as_deref().unwrap_or("").starts_with("sym://"));

        assert!(
            semantic
                .hunk_symbols
                .iter()
                .any(|h| h.symbols.iter().any(|s| s.contains("changed"))),
            "hunk should be owned by the changed function: {:?}",
            semantic.hunk_symbols
        );
    }

    #[test]
    fn added_and_removed_symbols_are_reported() {
        let old = "pub fn removed() {}\npub fn kept() {}\n";
        let new = "pub fn kept() {}\npub fn added() {}\n";
        let semantic = annotate_sources(old, new).expect("semantic diff");
        let types: Vec<_> = semantic
            .symbols
            .iter()
            .map(|s| (s.name.as_str(), s.change))
            .collect();
        assert!(types.contains(&("added", crate::diff::ir::SymbolChangeType::Added)));
        assert!(types.contains(&("removed", crate::diff::ir::SymbolChangeType::Removed)));
    }

    #[test]
    fn comment_only_change_has_no_semantic_delta() {
        let old = "// one\npub fn kept() {}\n";
        let new = "// two\npub fn kept() {}\n";
        assert!(annotate_sources(old, new).is_none());
    }
}
