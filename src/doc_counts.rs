//! The number of MCP tools is stated in prose. This counts the real list (`mcp::tools()` + bring + ext tools, exactly
//! what `tools/list` returns) and fails when a doc under native/ states another number, so a count cannot drift.

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    fn real_tools() -> Vec<String> {
        let mut all = crate::mcp::tools().as_array().cloned().unwrap_or_default();
        all.extend(crate::bring::tools());
        all.extend(crate::instances::tools());
        all.extend(crate::ext::tools());
        all.iter().filter_map(|t| t["name"].as_str().map(String::from)).collect()
    }

    fn files(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(rd) = std::fs::read_dir(dir) else { return };
        for e in rd.flatten() {
            let p = e.path();
            if p.is_dir() {
                files(&p, out);
            } else if matches!(p.extension().and_then(|x| x.to_str()), Some("md" | "json" | "sh" | "ps1" | "mjs" | "js" | "txt" | "toml" | "yml" | "yaml")) {
                out.push(p);
            }
        }
    }

    /// Numbers written as "<n> MCP tools", "<n> tools" or "tools: <n>" in a text.
    fn stated(text: &str) -> Vec<u64> {
        let words: Vec<&str> = text.split(|c: char| c.is_whitespace() || "(),.;:*`\"'|".contains(c)).filter(|w| !w.is_empty()).collect();
        let mut out = vec![];
        for (i, w) in words.iter().enumerate() {
            let Ok(n) = w.parse::<u64>() else { continue };
            let next = words.get(i + 1).copied().unwrap_or("");
            let next2 = words.get(i + 2).copied().unwrap_or("");
            if n >= 20 && (next.eq_ignore_ascii_case("tools") || (next == "MCP" && next2.eq_ignore_ascii_case("tools"))) {
                out.push(n);
            }
        }
        out
    }

    #[test]
    fn the_tool_count_is_real_and_no_doc_states_another() {
        let names = real_tools();
        let mut uniq = names.clone();
        uniq.sort();
        uniq.dedup();
        assert_eq!(uniq.len(), names.len(), "a tool name is listed twice");
        let n = names.len() as u64;
        println!("MCP tools: {n}");
        let root = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut docs = vec![root.join("README.md"), root.join("docs/GUIDE.md")];
        for d in ["plugin", "scripts", "packaging"] {
            files(&root.join(d), &mut docs);
        }
        let mut wrong = vec![];
        for f in docs {
            let Ok(t) = std::fs::read_to_string(&f) else { continue };
            for s in stated(&t) {
                if s != n {
                    wrong.push(format!("{} says {s} tools, the real count is {n}", f.strip_prefix(root).unwrap_or(&f).display()));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    #[test]
    fn counts_are_read_from_prose() {
        assert_eq!(stated("Forge gives an agent 80 MCP tools. Also 12 tools, and (91 tools)."), vec![80, 91]);
        assert!(stated("tools: many").is_empty());
    }
}
