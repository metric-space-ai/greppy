//! Calls whose receiver type the source does not prove, seen from the caller.
//! `who-calls` lists them as possible callers; `callees`, `path` and `impact`
//! say with this module that a chain goes on, instead of ending without a word.

use crate::nav::nav_short_name;
use greppy_core::error::Result;
use greppy_store::{Edge, Node, Store};
use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap, HashSet};

const SHOWN: usize = 8;

fn reason(edge: &Edge) -> Option<&'static str> {
    let reasons = edge.properties.get("unresolved_reasons")?.as_array()?;
    let has = |name: &str| reasons.iter().any(|reason| reason.as_str() == Some(name));
    if has("receiver_type_unproven") {
        Some("receiver type not proven")
    } else if has("receiver_subtype") {
        Some("through a base type")
    } else {
        None
    }
}

fn call_line(edge: &Edge) -> u64 {
    let lines = edge.properties.get("lines").and_then(|v| v.as_array());
    lines
        .and_then(|lines| lines.iter().filter_map(|line| line.as_u64()).min())
        .or_else(|| edge.properties.get("line").and_then(|v| v.as_u64()))
        .unwrap_or(1)
}

type Callee = (u64, String, String, &'static str);

/// The definitions that calls in `sources` may reach, by the line of the call.
fn possible_callees(
    store: &Store,
    sources: &[i64],
    keeps: impl Fn(&str) -> bool,
) -> Result<Vec<Callee>> {
    let mut rows = Vec::new();
    for source in sources {
        for edge in store.outgoing_edges(*source, Some("POSSIBLE_CALLS"), 1024)? {
            let (Some(reason), Some(node)) = (reason(&edge), store.get_node(edge.target_id)?)
            else {
                continue;
            };
            if keeps(&node.file_path) {
                let place = format!("{}:{}", node.file_path, node.start_line.max(1));
                rows.push((call_line(&edge), place, nav_short_name(&node), reason));
            }
        }
    }
    rows.sort();
    rows.dedup();
    Ok(rows)
}

pub(crate) fn print_possible_callees(
    store: &Store,
    sources: &[i64],
    keeps: impl Fn(&str) -> bool,
    all: bool,
) -> Result<usize> {
    let rows = possible_callees(store, sources, keeps)?;
    let shown = if all { rows.len() } else { SHOWN };
    for (line, place, name, reason) in rows.iter().take(shown) {
        println!("possible callee: {place} {name} — called in line {line}, {reason}");
    }
    if rows.len() > shown {
        println!("+ {} more possible callees — add --all", rows.len() - shown);
    }
    Ok(rows.len())
}

/// Where the tree of `impact` ends only because a receiver type is unknown:
/// what the symbol itself may call, or the outermost callers in `ends` that may
/// have callers themselves.
pub(crate) fn print_possible_impact(
    store: &Store,
    dir: greppy_search::ReachDirection,
    starts: &[i64],
    ends: &[i64],
    symbol: &str,
) -> Result<()> {
    if matches!(dir, greppy_search::ReachDirection::Outgoing) {
        let count = possible_callees(store, starts, |_| true)?.len();
        if count > 0 {
            println!(
                "+ {count} possible callees whose receiver type is not proven — greppy callees {symbol}"
            );
        }
        return Ok(());
    }
    let mut names = Vec::new();
    for id in ends {
        let incoming = store.incoming_edges(*id, Some("POSSIBLE_CALLS"), 64)?;
        if incoming.iter().any(|edge| reason(edge).is_some()) {
            names.extend(store.get_node(*id)?.map(|node| nav_short_name(&node)));
        }
    }
    names.sort();
    names.dedup();
    if let Some(first) = names.first() {
        let more = match names.len() {
            1..=3 => String::new(),
            count => format!(" and {} more", count - 3),
        };
        println!(
            "+ possible callers, receiver type not proven, of {}{more} — greppy who-calls {first}",
            names[..names.len().min(3)].join(", ")
        );
    }
    Ok(())
}

/// The way from `from` to `to` with the fewest unproven calls, then the fewest
/// steps. `false` when there is none either.
pub(crate) fn print_possible_path(
    store: &Store,
    from: &Node,
    to: i64,
    names: (&str, &str),
    max_hops: usize,
) -> Result<bool> {
    const VISITED: usize = 20_000;
    let mut open = BinaryHeap::from([Reverse((0usize, 0usize, from.id))]);
    let mut came: HashMap<i64, (i64, u64, bool)> = HashMap::new();
    let mut best = HashMap::from([(from.id, (0usize, 0usize))]);
    let mut done = HashSet::new();
    while let Some(Reverse((unproven, hops, id))) = open.pop() {
        if id == to {
            break;
        }
        if !done.insert(id) || hops >= max_hops {
            continue;
        }
        if done.len() > VISITED {
            return Ok(false);
        }
        for (kind, possible) in [("CALLS", false), ("POSSIBLE_CALLS", true)] {
            for edge in store.outgoing_edges(id, Some(kind), 1024)? {
                if possible && reason(&edge).is_none() {
                    continue;
                }
                let cost = (unproven + usize::from(possible), hops + 1);
                if best.get(&edge.target_id).is_none_or(|known| cost < *known) {
                    best.insert(edge.target_id, cost);
                    came.insert(edge.target_id, (id, call_line(&edge), possible));
                    open.push(Reverse((cost.0, cost.1, edge.target_id)));
                }
            }
        }
    }
    if from.id == to || !came.contains_key(&to) {
        return Ok(false);
    }
    let mut steps = Vec::new();
    let mut at = to;
    while at != from.id {
        let Some(&(before, line, possible)) = came.get(&at) else {
            return Ok(false);
        };
        let (Some(caller), Some(node)) = (store.get_node(before)?, store.get_node(at)?) else {
            return Ok(false);
        };
        let mark = if possible { "  possible" } else { "" };
        let name = nav_short_name(&node);
        steps.push(format!("{}:{line}  {name}{mark}", caller.file_path));
        at = before;
    }
    println!(
        "no proven path from {} to {}; a possible one, by calls whose receiver type is not proven:",
        names.0, names.1
    );
    let name = nav_short_name(from);
    println!("{}:{}  {name}", from.file_path, from.start_line.max(1));
    for (depth, step) in steps.iter().rev().enumerate() {
        println!("{}{step}", "  ".repeat(depth + 1));
    }
    Ok(true)
}
