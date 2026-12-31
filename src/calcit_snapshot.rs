use std::collections::{BTreeMap, BTreeSet, HashMap};

use cirru_parser::Cirru;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SnapshotEntryPoint {
    pub name: String,
    pub init_fn: Option<String>,
    pub reload_fn: Option<String>,
    pub mode: Option<String>,
    pub description: Option<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SnapshotDef {
    pub id: String,
    pub ns: String,
    pub name: String,
    pub head: String,
    pub doc: String,
    pub code: Cirru,
    pub schema: Option<Cirru>,
    pub examples: Vec<Cirru>,
    pub calls: Vec<String>,
    pub callers: Vec<String>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct SnapshotNamespace {
    pub name: String,
    pub doc: String,
    pub ns_code: Option<Cirru>,
    /// Short alias or imported symbol -> target namespace
    pub imports: HashMap<String, String>,
    /// Namespace alias -> full namespace name (from `(:as alias)`)
    pub ns_aliases: HashMap<String, String>,
    pub defs: BTreeMap<String, SnapshotDef>,
}

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct CalcitSnapshot {
    pub package: String,
    pub about: Option<String>,
    pub entries: Vec<SnapshotEntryPoint>,
    pub namespaces: BTreeMap<String, SnapshotNamespace>,
}

impl CalcitSnapshot {
    pub fn lookup_def(&self, id: &str) -> Option<&SnapshotDef> {
        let (ns, name) = id.split_once('/')?;
        self.namespaces.get(ns)?.defs.get(name)
    }

    /// Resolve a symbol leaf inside `ns_name` to a known definition ID (`ns/def`).
    pub fn resolve_symbol(&self, ns_name: &str, leaf: &str) -> Option<String> {
        if leaf.is_empty()
            || leaf.starts_with('|')
            || leaf.starts_with('"')
            || leaf.starts_with(':')
            || leaf.starts_with('\'')
            || leaf.chars().next().is_some_and(|c| c.is_ascii_digit())
        {
            return None;
        }

        let ns = self.namespaces.get(ns_name)?;

        // 1. Qualified `alias/name` or `full.ns/name`
        if let Some((prefix, sym)) = leaf.split_once('/') {
            let target_ns = ns
                .ns_aliases
                .get(prefix)
                .map(String::as_str)
                .unwrap_or(prefix);
            if self
                .namespaces
                .get(target_ns)
                .is_some_and(|t| t.defs.contains_key(sym))
            {
                return Some(format!("{target_ns}/{sym}"));
            }
            return None;
        }

        // 2. Local definition in the same namespace
        if ns.defs.contains_key(leaf) {
            return Some(format!("{ns_name}/{leaf}"));
        }

        // 3. Explicitly `:refer`-ed symbol from another namespace
        if let Some(target_ns) = ns.imports.get(leaf)
            && self
                .namespaces
                .get(target_ns)
                .is_some_and(|t| t.defs.contains_key(leaf))
        {
            return Some(format!("{target_ns}/{leaf}"));
        }

        None
    }

    pub fn total_defs(&self) -> usize {
        self.namespaces.values().map(|n| n.defs.len()).sum()
    }
}

/// Detect and parse a Calcit snapshot `.cirru` file.
/// Returns `Some(CalcitSnapshot)` only when the top-level Cirru EDN map has `:package` and `:files`.
pub fn parse_calcit_snapshot(source: &str) -> Option<CalcitSnapshot> {
    let nodes = cirru_parser::parse(source).ok()?;
    if nodes.len() != 1 {
        return None;
    }
    let root_pairs = extract_map_pairs(&nodes[0])?;

    let package = root_pairs
        .get(":package")
        .and_then(|v| extract_string(v))?;
    let files_node = root_pairs.get(":files")?;
    let files_pairs = extract_map_pairs(files_node)?;

    let about = root_pairs.get(":about").and_then(|v| extract_string(v));

    // Parse `:entries`
    let mut entries = Vec::new();
    if let Some(entries_node) = root_pairs.get(":entries")
        && let Some(entry_map) = extract_map_pairs(entries_node)
    {
        for (raw_name, val) in entry_map {
            let name = raw_name.trim_start_matches(':').to_string();
            if let Some(fields) = extract_map_pairs(val) {
                entries.push(SnapshotEntryPoint {
                    name,
                    init_fn: fields.get(":init-fn").and_then(|v| extract_symbol_or_str(v)),
                    reload_fn: fields
                        .get(":reload-fn")
                        .and_then(|v| extract_symbol_or_str(v)),
                    mode: fields.get(":mode").and_then(|v| extract_symbol_or_str(v)),
                    description: fields
                        .get(":description")
                        .and_then(|v| extract_string(v))
                        .filter(|s| !s.is_empty()),
                });
            }
        }
    }
    // Also support older top-level `:configs` (`:init-fn`, `:reload-fn`) if `:entries` is empty.
    if entries.is_empty()
        && let Some(cfg_node) = root_pairs.get(":configs")
        && let Some(fields) = extract_map_pairs(cfg_node)
    {
        let init_fn = fields.get(":init-fn").and_then(|v| extract_symbol_or_str(v));
        let reload_fn = fields
            .get(":reload-fn")
            .and_then(|v| extract_symbol_or_str(v));
        if init_fn.is_some() || reload_fn.is_some() {
            entries.push(SnapshotEntryPoint {
                name: "default".into(),
                init_fn,
                reload_fn,
                mode: None,
                description: None,
            });
        }
    }

    // Parse `:files` -> namespaces & defs
    let mut namespaces: BTreeMap<String, SnapshotNamespace> = BTreeMap::new();
    for (raw_ns, file_val) in files_pairs {
        let ns_name = strip_edn_key(&raw_ns);
        let Some(file_fields) = extract_record_or_map_pairs(file_val) else {
            continue;
        };

        let (ns_code, ns_doc) = if let Some(ns_entry) = file_fields.get(":ns") {
            if let Some(ns_fields) = extract_record_or_map_pairs(ns_entry) {
                let code = ns_fields.get(":code").map(|c| unwrap_quote(c));
                let doc = ns_fields
                    .get(":doc")
                    .and_then(|v| extract_string(v))
                    .unwrap_or_default();
                (code, doc)
            } else {
                (Some(unwrap_quote(ns_entry)), String::new())
            }
        } else {
            (None, String::new())
        };

        let (imports, ns_aliases) = ns_code
            .as_ref()
            .map(extract_ns_imports)
            .unwrap_or_default();

        let mut defs = BTreeMap::new();
        if let Some(defs_node) = file_fields.get(":defs")
            && let Some(defs_map) = extract_map_pairs(defs_node)
        {
            for (raw_def_name, def_val) in defs_map {
                let def_name = strip_edn_key(&raw_def_name);
                let (code, doc, schema, examples) =
                    if let Some(df) = extract_record_or_map_pairs(def_val) {
                        let code = df
                            .get(":code")
                            .map(|c| unwrap_quote(c))
                            .unwrap_or_else(|| Cirru::List(Vec::new()));
                        let doc = df
                            .get(":doc")
                            .and_then(|v| extract_string(v))
                            .unwrap_or_default();
                        let schema = df.get(":schema").map(|s| unwrap_quote(s));
                        let examples = df
                            .get(":examples")
                            .map(|e| extract_list_items(e))
                            .unwrap_or_default();
                        (code, doc, schema, examples)
                    } else {
                        (unwrap_quote(def_val), String::new(), None, Vec::new())
                    };

                let head = match &code {
                    Cirru::List(items) => match items.first() {
                        Some(Cirru::Leaf(s)) => s.to_string(),
                        _ => String::new(),
                    },
                    Cirru::Leaf(s) => s.to_string(),
                };

                let id = format!("{ns_name}/{def_name}");
                defs.insert(
                    def_name.clone(),
                    SnapshotDef {
                        id,
                        ns: ns_name.clone(),
                        name: def_name,
                        head,
                        doc,
                        code,
                        schema,
                        examples,
                        calls: Vec::new(),
                        callers: Vec::new(),
                    },
                );
            }
        }

        namespaces.insert(
            ns_name.clone(),
            SnapshotNamespace {
                name: ns_name,
                doc: ns_doc,
                ns_code,
                imports,
                ns_aliases,
                defs,
            },
        );
    }

    let mut snapshot = CalcitSnapshot {
        package,
        about,
        entries,
        namespaces,
    };

    // Populate `calls` and `callers` cross-references across all definitions.
    let mut all_calls: HashMap<String, Vec<String>> = HashMap::new();
    let mut all_callers: HashMap<String, BTreeSet<String>> = HashMap::new();

    for (ns_name, ns) in &snapshot.namespaces {
        for def in ns.defs.values() {
            let mut found = BTreeSet::new();
            collect_referenced_defs(&snapshot, ns_name, &def.id, &def.code, &mut found);
            let calls_vec: Vec<String> = found.into_iter().collect();
            for target in &calls_vec {
                all_callers
                    .entry(target.clone())
                    .or_default()
                    .insert(def.id.clone());
            }
            all_calls.insert(def.id.clone(), calls_vec);
        }
    }

    for ns in snapshot.namespaces.values_mut() {
        for def in ns.defs.values_mut() {
            if let Some(c) = all_calls.remove(&def.id) {
                def.calls = c;
            }
            if let Some(cs) = all_callers.remove(&def.id) {
                def.callers = cs.into_iter().collect();
            }
        }
    }

    Some(snapshot)
}

fn collect_referenced_defs(
    snapshot: &CalcitSnapshot,
    ns_name: &str,
    self_id: &str,
    node: &Cirru,
    out: &mut BTreeSet<String>,
) {
    match node {
        Cirru::Leaf(s) => {
            if let Some(target) = snapshot.resolve_symbol(ns_name, s)
                && target != self_id
            {
                out.insert(target);
            }
        }
        Cirru::List(items) => {
            for item in items {
                collect_referenced_defs(snapshot, ns_name, self_id, item, out);
            }
        }
    }
}

fn extract_ns_imports(ns_code: &Cirru) -> (HashMap<String, String>, HashMap<String, String>) {
    let mut imports = HashMap::new();
    let mut aliases = HashMap::new();

    let Cirru::List(top) = ns_code else {
        return (imports, aliases);
    };

    for item in top {
        let Cirru::List(clause) = item else {
            continue;
        };
        let Some(Cirru::Leaf(head)) = clause.first() else {
            continue;
        };
        if &**head != ":require" {
            continue;
        }
        for spec in &clause[1..] {
            let Cirru::List(parts) = spec else {
                continue;
            };
            let Some(Cirru::Leaf(req_ns)) = parts.first() else {
                continue;
            };
            let req_ns_str = req_ns.to_string();
            let mut i = 1;
            while i < parts.len() {
                if let Cirru::Leaf(kw) = &parts[i] {
                    if &**kw == ":as"
                        && let Some(Cirru::Leaf(alias)) = parts.get(i + 1)
                    {
                        aliases.insert(alias.to_string(), req_ns_str.clone());
                        i += 2;
                        continue;
                    }
                    if &**kw == ":refer"
                        && let Some(Cirru::List(syms)) = parts.get(i + 1)
                    {
                        for sym in syms {
                            if let Cirru::Leaf(s) = sym
                                && &**s != "[]"
                            {
                                imports.insert(s.to_string(), req_ns_str.clone());
                            }
                        }
                        i += 2;
                        continue;
                    }
                }
                i += 1;
            }
        }
    }

    (imports, aliases)
}

fn extract_map_pairs(node: &Cirru) -> Option<BTreeMap<String, &Cirru>> {
    let Cirru::List(items) = node else {
        return None;
    };
    let Some(Cirru::Leaf(head)) = items.first() else {
        return None;
    };
    if &**head != "{}" {
        return None;
    }
    let mut map = BTreeMap::new();
    for pair in &items[1..] {
        if let Cirru::List(kv) = pair
            && kv.len() >= 2
            && let Cirru::Leaf(k) = &kv[0]
        {
            map.insert(k.to_string(), &kv[1]);
        }
    }
    Some(map)
}

fn extract_record_or_map_pairs(node: &Cirru) -> Option<BTreeMap<String, &Cirru>> {
    let Cirru::List(items) = node else {
        return None;
    };
    let Some(Cirru::Leaf(head)) = items.first() else {
        return None;
    };
    let start_idx = if &**head == "{}" {
        1
    } else if &**head == "%{}" {
        // `%{}` record: `(%{} 'RecordName (:k v) ...)`
        2
    } else {
        return None;
    };
    if items.len() < start_idx {
        return None;
    }
    let mut map = BTreeMap::new();
    for pair in &items[start_idx..] {
        if let Cirru::List(kv) = pair
            && kv.len() >= 2
            && let Cirru::Leaf(k) = &kv[0]
        {
            map.insert(k.to_string(), &kv[1]);
        }
    }
    Some(map)
}

fn extract_list_items(node: &Cirru) -> Vec<Cirru> {
    let Cirru::List(items) = node else {
        return Vec::new();
    };
    if let Some(Cirru::Leaf(head)) = items.first()
        && &**head == "[]"
    {
        return items[1..].iter().map(unwrap_quote).collect();
    }
    Vec::new()
}

fn unwrap_quote(node: &Cirru) -> Cirru {
    if let Cirru::List(items) = node
        && items.len() == 2
        && let Cirru::Leaf(head) = &items[0]
        && &**head == "quote"
    {
        return items[1].clone();
    }
    node.clone()
}

fn extract_string(node: &Cirru) -> Option<String> {
    let Cirru::Leaf(s) = node else {
        return None;
    };
    let raw = s.as_ref();
    if let Some(rest) = raw.strip_prefix('|') {
        Some(rest.to_string())
    } else if let Some(rest) = raw.strip_prefix('"') {
        Some(rest.trim_end_matches('"').to_string())
    } else {
        Some(raw.to_string())
    }
}

fn extract_symbol_or_str(node: &Cirru) -> Option<String> {
    let Cirru::Leaf(s) = node else {
        return None;
    };
    Some(strip_edn_key(s))
}

fn strip_edn_key(raw: &str) -> String {
    raw.trim_start_matches('\'')
        .trim_start_matches('|')
        .trim_start_matches(':')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_and_parses_calcit_snapshot() {
        let sample = r#"{}
  :package |test-doc-smoke
  :entries $ {} $ :default
    {} (:description |) (:init-fn 'test-doc-smoke.main/main!) (:mode :native) (:reload-fn 'test-doc-smoke.main/reload!)
  :files $ {} $ 'test-doc-smoke.main
    %{} 'FileEntry
      :defs $ {}
        'helper $ %{} 'CodeEntry (:doc "|Helper fn")
          :code $ quote $ defn helper (x)
            + x 1
        'main! $ %{} 'CodeEntry (:doc "|Entry point")
          :code $ quote $ defn main! ()
            println $ helper 41
"#;
        let snap = parse_calcit_snapshot(sample).expect("should detect Calcit snapshot");
        assert_eq!(snap.package, "test-doc-smoke");
        assert_eq!(snap.entries.len(), 1);
        assert_eq!(
            snap.entries[0].init_fn.as_deref(),
            Some("test-doc-smoke.main/main!")
        );
        let main_def = snap
            .lookup_def("test-doc-smoke.main/main!")
            .expect("main! def");
        assert_eq!(main_def.head, "defn");
        assert_eq!(main_def.doc, "Entry point");
        assert_eq!(main_def.calls, vec!["test-doc-smoke.main/helper"]);

        let helper_def = snap
            .lookup_def("test-doc-smoke.main/helper")
            .expect("helper def");
        assert_eq!(helper_def.callers, vec!["test-doc-smoke.main/main!"]);
    }

    #[test]
    fn non_snapshot_cirru_returns_none() {
        let plain = "defn fib (x)\n  + x 1\n";
        assert!(parse_calcit_snapshot(plain).is_none());
    }
}
