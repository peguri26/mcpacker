use std::collections::{HashMap, HashSet};

use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::net::download::Downloader;

pub async fn run(invert: bool, depth: Option<usize>, no_dedupe: bool, json: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let mut lock = Lock::load(&dir)?;

    // If lockfile entries lack dependency graph, attempt to hydrate them from Modrinth
    hydrate_dependencies_if_needed(&mut lock).await;

    let mods_by_slug: HashMap<String, LockedMod> = lock
        .mods
        .iter()
        .map(|m| (m.slug.clone(), m.clone()))
        .collect();

    // 1. JSON mode
    if json {
        let tree_json = build_json_tree(&inst, &lock, &mods_by_slug, invert, depth);
        println!("{}", serde_json::to_string_pretty(&tree_json)?);
        return Ok(());
    }

    // 2. Text Tree mode (cargo-tree style)
    let root_label = format!(
        "{} v{} ({})",
        inst.instance.name, inst.instance.minecraft, inst.instance.loader
    );
    println!("{root_label}");

    let mut printed_nodes = HashSet::new();
    // Slugs on the path currently being printed, for cycle detection
    let mut path: HashSet<String> = HashSet::new();

    if invert {
        // Inverse tree: child -> parents (who depends on what)
        let mut reverse_adj: HashMap<String, Vec<String>> = HashMap::new();
        for m in &lock.mods {
            for dep in &m.dependencies {
                reverse_adj
                    .entry(dep.clone())
                    .or_default()
                    .push(m.slug.clone());
            }
        }

        // Roots for inverse tree: mods that are dependencies of others
        let mut roots: Vec<String> = reverse_adj.keys().cloned().collect();
        roots.sort();

        let total_roots = roots.len();
        let ctx = PrintContext {
            adj: &reverse_adj,
            mods: &mods_by_slug,
            max_depth: depth,
            no_dedupe,
        };
        for (i, root_slug) in roots.iter().enumerate() {
            let is_last = i + 1 == total_roots;
            path.clear();
            print_tree_node(
                root_slug,
                "",
                is_last,
                &mut printed_nodes,
                &mut path,
                1,
                &ctx,
            );
        }
    } else {
        // Forward tree: declared dependencies -> their transitive dependencies
        let mut adj: HashMap<String, Vec<String>> = HashMap::new();
        for m in &lock.mods {
            let mut deps = m.dependencies.clone();
            deps.sort();
            adj.insert(m.slug.clone(), deps);
        }

        // Roots for forward tree: directly declared dependencies
        let mut roots: Vec<String> = lock
            .mods
            .iter()
            .filter(|m| m.declared || inst.dependencies.contains_key(&m.slug))
            .map(|m| m.slug.clone())
            .collect();
        roots.sort();
        roots.dedup();

        let total_roots = roots.len();
        let ctx = PrintContext {
            adj: &adj,
            mods: &mods_by_slug,
            max_depth: depth,
            no_dedupe,
        };
        for (i, root_slug) in roots.iter().enumerate() {
            let is_last = i + 1 == total_roots;
            path.clear();
            print_tree_node(
                root_slug,
                "",
                is_last,
                &mut printed_nodes,
                &mut path,
                1,
                &ctx,
            );
        }
    }

    Ok(())
}

struct PrintContext<'a> {
    adj: &'a HashMap<String, Vec<String>>,
    mods: &'a HashMap<String, LockedMod>,
    max_depth: Option<usize>,
    no_dedupe: bool,
}

#[allow(clippy::too_many_arguments)]
fn print_tree_node(
    slug: &str,
    prefix: &str,
    is_last: bool,
    visited: &mut HashSet<String>,
    ancestors: &mut HashSet<String>,
    current_depth: usize,
    ctx: &PrintContext,
) {
    let branch = if is_last { "└── " } else { "├── " };
    let node_desc = format_node_label(slug, ctx.mods.get(slug));

    // A slug already on this path is a cycle: stop here whatever the dedupe setting, or the
    // recursion never terminates (a two-mod cycle used to write ~140 MB and then overflow the
    // stack). `--no-dedupe` only reprints mods seen elsewhere in the tree.
    if ancestors.contains(slug) {
        println!("{prefix}{branch}{node_desc} (cycle)");
        return;
    }
    if !ctx.no_dedupe {
        if visited.contains(slug) {
            println!("{prefix}{branch}{node_desc} (*)");
            return;
        }
        visited.insert(slug.to_string());
    }
    println!("{prefix}{branch}{node_desc}");

    if let Some(max) = ctx.max_depth
        && current_depth >= max
    {
        return;
    }

    ancestors.insert(slug.to_string());
    if let Some(children) = ctx.adj.get(slug) {
        let child_prefix = format!("{}{}", prefix, if is_last { "    " } else { "│   " });
        let total_children = children.len();
        for (i, child_slug) in children.iter().enumerate() {
            let child_is_last = i + 1 == total_children;
            print_tree_node(
                child_slug,
                &child_prefix,
                child_is_last,
                visited,
                ancestors,
                current_depth + 1,
                ctx,
            );
        }
    }
    ancestors.remove(slug);
}

fn format_node_label(slug: &str, m: Option<&LockedMod>) -> String {
    let Some(m) = m else {
        return slug.to_string();
    };
    if !m.can_download() {
        return format!("{slug} (local file)");
    }
    if !m.name.is_empty() {
        format!("{} ({})", m.name, m.slug)
    } else {
        m.slug.clone()
    }
}

/// Fallback: if lockfile was created before dependencies tracking was added, query Modrinth
async fn hydrate_dependencies_if_needed(lock: &mut Lock) {
    let needs_hydrate = lock
        .mods
        .iter()
        .any(|m| m.dependencies.is_empty() && !m.version_id.is_empty());

    if !needs_hydrate {
        return;
    }

    let cfg = Config::load().unwrap_or_default();
    let dl = Downloader::new(&cfg);

    let mut project_to_slug = HashMap::new();
    for m in &lock.mods {
        project_to_slug.insert(m.project_id.clone(), m.slug.clone());
        project_to_slug.insert(m.slug.clone(), m.slug.clone());
    }

    for m in &mut lock.mods {
        if !m.dependencies.is_empty() || m.version_id.is_empty() {
            continue;
        }
        let url = format!("https://api.modrinth.com/v2/version/{}", m.version_id);
        if let Ok(text) = dl.get_text(&url).await
            && let Ok(v) = serde_json::from_str::<serde_json::Value>(&text)
            && let Some(deps) = v["dependencies"].as_array()
        {
            for d in deps {
                if d["dependency_type"].as_str() == Some("required")
                    && let Some(pid) = d["project_id"].as_str()
                {
                    let target_slug = project_to_slug
                        .get(pid)
                        .cloned()
                        .unwrap_or_else(|| pid.to_string());
                    m.dependencies.push(target_slug);
                }
            }
            m.dependencies.dedup();
        }
    }
}

fn build_json_tree(
    inst: &Instance,
    lock: &Lock,
    mods: &HashMap<String, LockedMod>,
    invert: bool,
    max_depth: Option<usize>,
) -> serde_json::Value {
    let mut adj: HashMap<String, Vec<String>> = HashMap::new();
    if invert {
        for m in &lock.mods {
            for dep in &m.dependencies {
                adj.entry(dep.clone()).or_default().push(m.slug.clone());
            }
        }
    } else {
        for m in &lock.mods {
            adj.insert(m.slug.clone(), m.dependencies.clone());
        }
    }

    let roots: Vec<String> = if invert {
        let mut r: Vec<String> = adj.keys().cloned().collect();
        r.sort();
        r
    } else {
        let mut r: Vec<String> = lock
            .mods
            .iter()
            .filter(|m| m.declared || inst.dependencies.contains_key(&m.slug))
            .map(|m| m.slug.clone())
            .collect();
        r.sort();
        r.dedup();
        r
    };

    // Cycles are possible in a lockfile (two mods declaring each other): without a visited
    // set the JSON builder recursed until the stack overflowed.
    let mut visited: HashSet<String> = HashSet::new();
    let nodes: Vec<serde_json::Value> = roots
        .iter()
        .map(|r| build_json_node(r, &adj, mods, 1, max_depth, &mut visited))
        .collect();

    serde_json::json!({
        "instance": inst.instance.name,
        "minecraft": inst.instance.minecraft,
        "loader": inst.instance.loader,
        "invert": invert,
        "dependencies": nodes
    })
}

#[allow(clippy::too_many_arguments)]
fn build_json_node(
    slug: &str,
    adj: &HashMap<String, Vec<String>>,
    mods: &HashMap<String, LockedMod>,
    depth: usize,
    max_depth: Option<usize>,
    visited: &mut HashSet<String>,
) -> serde_json::Value {
    const HARD_DEPTH_LIMIT: usize = 64;
    let m = mods.get(slug);
    let mut children_json = Vec::new();
    let repeat = !visited.insert(slug.to_string());

    if !repeat
        && depth < HARD_DEPTH_LIMIT
        && max_depth.is_none_or(|max| depth < max)
        && let Some(children) = adj.get(slug)
    {
        for child in children {
            children_json.push(build_json_node(
                child,
                adj,
                mods,
                depth + 1,
                max_depth,
                visited,
            ));
        }
    }

    serde_json::json!({
        "slug": slug,
        "name": m.map(|x| x.name.as_str()).unwrap_or(slug),
        "version_id": m.map(|x| x.version_id.as_str()).unwrap_or(""),
        "filename": m.map(|x| x.filename.as_str()).unwrap_or(""),
        // Already listed above: the edge exists but the subtree is not repeated
        "repeat": repeat,
        "dependencies": children_json
    })
}
