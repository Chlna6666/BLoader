use std::borrow::Cow;
use std::collections::{HashMap, HashSet};

/// A BLoader-owned native Mod. LeviLamina's own versioned manifest
/// dependencies remain the responsibility of its registrar.
pub(super) struct ModNode<I, D> {
    pub id: I,
    pub dependencies: D,
}

pub(super) struct LoadPlan {
    pub order: Vec<usize>,
    pub rejected: Vec<(usize, String)>,
}

#[derive(Clone, Copy)]
enum State {
    Unseen,
    Visiting,
    Ready,
    Failed,
}

struct Visit {
    index: usize,
    next_dependency: usize,
}

#[derive(Clone, Copy)]
enum Provider {
    Unique(usize),
    Duplicate(usize),
}

/// Deterministic depth-first topological planning, with an explicit stack so
/// dependency depth cannot exhaust the game's startup stack. Empty/duplicate
/// IDs, missing dependencies, cycles and rejected providers still fail.
pub(super) fn plan_mods<I: AsRef<str>, D: AsRef<[String]>>(
    nodes: &[ModNode<I, D>],
    already_ready: &HashSet<String>,
) -> LoadPlan {
    let mut by_id = HashMap::<Cow<'_, str>, Provider>::with_capacity(nodes.len());
    for (index, node) in nodes.iter().enumerate() {
        by_id
            .entry(folded(node.id.as_ref()))
            .and_modify(|slot| *slot = Provider::Duplicate(index))
            .or_insert(Provider::Unique(index));
    }
    let mut states = vec![State::Unseen; nodes.len()];
    let mut errors = vec![None::<String>; nodes.len()];
    let mut order = Vec::with_capacity(nodes.len());
    let mut stack = Vec::<Visit>::new();

    for start in 0..nodes.len() {
        if !matches!(states[start], State::Unseen) {
            continue;
        }
        enter(start, &nodes, &by_id, &mut states, &mut errors, &mut stack);
        while let Some(frame) = stack.last_mut() {
            let i = frame.index;
            let node = &nodes[i];
            let Some(dep) = node.dependencies.as_ref().get(frame.next_dependency) else {
                states[i] = State::Ready;
                order.push(i);
                stack.pop();
                continue;
            };
            let required = folded(dep);
            if !already_ready.is_empty() && already_ready.contains(required.as_ref()) {
                frame.next_dependency += 1;
                continue;
            }
            let failure = match by_id.get(required.as_ref()) {
                Some(Provider::Unique(target)) => match states[*target] {
                    State::Unseen => {
                        enter(
                            *target,
                            &nodes,
                            &by_id,
                            &mut states,
                            &mut errors,
                            &mut stack,
                        );
                        continue;
                    }
                    State::Ready => {
                        frame.next_dependency += 1;
                        continue;
                    }
                    State::Visiting => {
                        format!("dependency cycle involving {}", nodes[*target].id.as_ref())
                    }
                    State::Failed => errors[*target].as_ref().unwrap().clone(),
                },
                Some(Provider::Duplicate(last)) => {
                    // Preserve the original last-provider detail for a
                    // dependency with a case-insensitive duplicated ID.
                    format!("empty or duplicated Mod ID: {}", nodes[*last].id.as_ref())
                }
                None => format!("missing dependency {dep}"),
            };
            errors[i] = Some(format!("{} requires {dep}: {failure}", node.id.as_ref()));
            states[i] = State::Failed;
            stack.pop();
        }
    }
    let rejected = errors
        .into_iter()
        .enumerate()
        .filter_map(|(i, e)| e.map(|e| (i, e)))
        .collect();
    LoadPlan { order, rejected }
}

fn enter<I: AsRef<str>, D>(
    index: usize,
    nodes: &[ModNode<I, D>],
    ids: &HashMap<Cow<'_, str>, Provider>,
    state: &mut [State],
    errors: &mut [Option<String>],
    stack: &mut Vec<Visit>,
) {
    let id = nodes[index].id.as_ref();
    let normalized = folded(id);
    if normalized.is_empty() || matches!(ids.get(normalized.as_ref()), Some(Provider::Duplicate(_)))
    {
        errors[index] = Some(format!("empty or duplicated Mod ID: {id}"));
        state[index] = State::Failed;
    } else {
        state[index] = State::Visiting;
        stack.push(Visit {
            index,
            next_dependency: 0,
        });
    }
}

fn folded(id: &str) -> Cow<'_, str> {
    let trimmed = id.trim();
    if trimmed.bytes().any(|b| b.is_ascii_uppercase()) {
        Cow::Owned(trimmed.to_ascii_lowercase())
    } else {
        Cow::Borrowed(trimmed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn node(id: &str, deps: &[&str]) -> ModNode<String, Vec<String>> {
        ModNode {
            id: id.into(),
            dependencies: deps.iter().map(|dep| (*dep).into()).collect(),
        }
    }

    #[test]
    fn preserves_casefold_duplicates_and_dependency_error_detail() {
        let mods = [
            node("native", &[" runtime "]),
            node("RUNTIME", &[]),
            node("runtime", &[]),
            node("独立", &[]),
        ];
        let plan = plan_mods(&mods, &HashSet::new());
        assert_eq!(plan.order, [3]);
        assert_eq!(plan.rejected.len(), 3);
        assert_eq!(plan.rejected[0].1, "native requires  runtime : empty or duplicated Mod ID: runtime");
    }
    #[test]
    fn orders_native_mods_after_their_runtime() {
        let mods = [node("ClientMod", &["BLRuntime"]), node("BLRuntime", &[])];
        let plan = plan_mods(&mods, &HashSet::new());
        assert_eq!(plan.order, [1, 0]);
        assert!(plan.rejected.is_empty());
    }

    #[test]
    fn supports_already_loaded_preloader() {
        let mods = [node("Addon", &["PreLoader"])];
        let ready = HashSet::from(["preloader".to_string()]);
        let plan = plan_mods(&mods, &ready);
        assert_eq!(plan.order, [0]);
        assert!(plan.rejected.is_empty());
    }

    #[test]
    fn missing_dependency_blocks_mod() {
        let plan = plan_mods(&[node("Addon", &["NotInstalled"])], &HashSet::new());
        assert!(plan.order.is_empty());
        assert_eq!(plan.rejected.len(), 1);
    }

    #[test]
    fn large_reversed_chain_is_ordered_without_call_stack_growth() {
        let nodes = (0..16_384)
            .map(|n| ModNode {
                id: format!("bench{n}"),
                dependencies: if n == 16_383 {
                    vec![]
                } else {
                    vec![format!("bench{}", n + 1)]
                },
            })
            .collect::<Vec<_>>();
        let plan = plan_mods(&nodes, &HashSet::new());
        assert!(plan.rejected.is_empty());
        assert!(plan.order.into_iter().eq((0..nodes.len()).rev()));
    }

    #[test]
    fn cycles_and_dependents_are_rejected() {
        let mods = [
            node("A", &["B"]),
            node("B", &["A"]),
            node("C", &["A"]),
        ];
        let plan = plan_mods(&mods, &HashSet::new());
        assert!(plan.order.is_empty());
        assert_eq!(plan.rejected.len(), 3);
    }
}
