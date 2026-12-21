//! Admission for the versioned payload at the writer and server boundaries.
//! It needs no GPU state or localized preset catalogue.
use super::{Extension, MAX_RECIPE, Result};
use crate::composition_v2::CompositionDataV2;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use uuid::Uuid;

const LIMIT: u64 = 600_000_000;
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Recipe {
    version: u16,
    bindings: Vec<Binding>,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Binding {
    target: Target,
    effect: Effect,
}
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Target {
    Fragment(Uuid),
    Collection(Uuid),
    Composition,
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Effect {
    preset: Option<Preset>,
    mode: Mode,
    tree: Node,
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Preset {
    Breathing,
    Bounce,
    Floating,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Mode {
    Group,
    Children { stagger_us: u64 },
    Leaves { stagger_us: u64 },
}
#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Node {
    Clip(Clip),
    Series(Vec<Node>),
    Parallel(Vec<Node>),
}
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Clip {
    duration_us: u64,
    translation: Vec<Key<3>>,
    rotation: Vec<Key<1>>,
    scale: Vec<Key<2>>,
}
#[derive(Serialize, Deserialize)]
#[serde(
    deny_unknown_fields,
    bound(
        serialize = "[f32;N]: Serialize",
        deserialize = "[f32;N]: Deserialize<'de>"
    )
)]
struct Key<const N: usize> {
    us: u64,
    value: [f32; N],
    curve: Curve,
}
#[derive(Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", deny_unknown_fields)]
enum Curve {
    Linear,
    Smooth,
    QuadraticOut,
    QuadraticOutBounce,
    ElasticOut { amplitude: f64, retention: f64 },
}

#[derive(Default)]
struct Cost {
    nodes: usize,
    clips: usize,
    keys: usize,
    incidences: usize,
    edges: Vec<(u64, i32)>,
}
struct Expansion {
    leaves: usize,
    group: bool,
    spread: u64,
}

impl Target {
    fn expand(self, graph: &CompositionDataV2, mode: Mode) -> Result<Expansion> {
        let single = |n: usize| {
            if matches!(mode, Mode::Group) && (1..=256).contains(&n) {
                Ok(Expansion {
                    leaves: n,
                    group: false,
                    spread: 0,
                })
            } else {
                Err("invalid fragment or composition target")
            }
        };
        let id = match self {
            Self::Composition => return single(graph.instances().len()),
            Self::Fragment(f) => {
                return single(usize::from(
                    graph.instances().iter().any(|i| i.instance_id() == f),
                ));
            }
            Self::Collection(id) => id,
        };
        let nodes = graph.collection_graph().collections();
        let members = |id| {
            nodes
                .iter()
                .find(|g| g.collection_id() == id)
                .map(|g| g.ordered_members())
                .ok_or("missing group")
        };
        let direct = members(id)?;
        let mut pending = vec![id];
        let mut left = nodes.len();
        let mut leaves = 0;
        while let Some(g) = pending.pop() {
            left = left.checked_sub(1).ok_or("cyclic group")?;
            for m in members(g)? {
                if let Some(sub) = m.target().collection_id() {
                    pending.push(sub)
                } else {
                    leaves += 1
                }
                if leaves > 256 || pending.len() > 256 {
                    return Err("group too large");
                }
            }
        }
        if leaves == 0 {
            return Err("empty group");
        }
        let (ranks, group, stagger) = match mode {
            Mode::Group => (1, true, 0),
            Mode::Children { stagger_us } => (
                direct.len(),
                direct.iter().any(|m| m.target().collection_id().is_some()),
                stagger_us,
            ),
            Mode::Leaves { stagger_us } => (leaves, false, stagger_us),
        };
        if !(1..=256).contains(&ranks) || stagger > LIMIT {
            return Err("invalid stagger");
        }
        Ok(Expansion {
            leaves,
            group,
            spread: stagger * (ranks as u64 - 1),
        })
    }
}
impl Cost {
    fn track<const N: usize>(&mut self, keys: &[Key<N>], duration: u64, scale: bool) -> Result<()> {
        if keys.is_empty() {
            return Ok(());
        }
        self.keys += keys.len();
        if self.keys > 1024
            || !(2..=64).contains(&keys.len())
            || keys[0].us != 0
            || keys.last().unwrap().us != duration
        {
            return Err("invalid motion keys");
        }
        let valid = |v: f32| v.is_finite() && (!scale || v > 0.);
        for (i, key) in keys.iter().enumerate() {
            if !key.value.iter().copied().all(valid) {
                return Err("invalid key value");
            }
            let extra = match key.curve {
                Curve::ElasticOut {
                    amplitude,
                    retention,
                } => {
                    if !(0.0..=1.0).contains(&amplitude) || !(0.0..1.0).contains(&retention) {
                        return Err("invalid elastic curve");
                    }
                    amplitude
                }
                _ => 0.,
            };
            if let Some(next) = keys.get(i + 1) {
                if next.us <= key.us {
                    return Err("unordered keys");
                }
                for (&a, b) in key.value.iter().zip(next.value) {
                    if !valid((f64::from(b) + (f64::from(b) - f64::from(a)) * extra) as f32) {
                        return Err("invalid interpolation");
                    }
                }
            }
        }
        Ok(())
    }

    fn visit(&mut self, tree: &Node, target: &Expansion, depth: usize, start: u64) -> Result<u64> {
        self.nodes += 1;
        if depth > 8 || self.nodes > 256 {
            return Err("program too deep or large");
        }
        let end = match tree {
            Node::Clip(c) => {
                self.incidences += target.leaves;
                self.clips += 1;
                if self.incidences > 1024
                    || self.clips > 128
                    || !(1..=LIMIT).contains(&c.duration_us)
                    || (c.translation.is_empty() && c.rotation.is_empty() && c.scale.is_empty())
                {
                    return Err("invalid clip or program budget");
                }
                self.track(&c.translation, c.duration_us, false)?;
                self.track(&c.rotation, c.duration_us, false)?;
                self.track(&c.scale, c.duration_us, true)?;
                if target.group
                    && (c.translation.iter().any(|k| k.value[2] != 0.)
                        || c.scale.iter().any(|k| k.value[0] != k.value[1]))
                {
                    return Err("incompatible group tracks");
                }
                let end = start + c.duration_us + target.spread;
                self.edges.extend([(start, 1), (end, -1)]);
                end
            }
            Node::Series(kids) | Node::Parallel(kids) => {
                if kids.is_empty() {
                    return Err("empty motion branch");
                }
                let mut end = start;
                for child in kids {
                    let at = if matches!(tree, Node::Series(_)) {
                        end
                    } else {
                        start
                    };
                    end = end.max(self.visit(child, target, depth + 1, at)?);
                }
                end
            }
        };
        if end > LIMIT {
            return Err("program too long");
        }
        Ok(end)
    }
}

impl Extension {
    fn parsed(&self, graph: &CompositionDataV2) -> Result<Recipe> {
        self.check_header(graph.composition_id())?;
        if self.document_revision != graph.revision() {
            return Err("motion revision mismatch");
        }
        graph.validate().map_err(|_| "invalid V2 scene")?;
        let root: Recipe = serde_json::from_slice(&self.recipe).map_err(|_| "malformed recipe")?;
        if root.version != 1
            || root.bindings.len() > 64
            || root.bindings.windows(2).any(|p| p[0].target >= p[1].target)
        {
            return Err("unsupported or unordered recipe");
        }
        let mut cost = Cost::default();
        for b in &root.bindings {
            cost.visit(
                &b.effect.tree,
                &b.target.expand(graph, b.effect.mode)?,
                1,
                0,
            )?;
        }
        cost.edges.sort_unstable();
        let mut live = 0;
        for (_, delta) in cost.edges {
            live += delta;
            if live > 64 {
                return Err("too many overlapping motion clips");
            }
        }
        Ok(root)
    }
    pub fn validate(&self, graph: &CompositionDataV2) -> Result<()> {
        self.parsed(graph).map(drop)
    }
    /// Both maps must come from the same publication clone as the graph.
    pub fn remap(
        &self,
        source: &CompositionDataV2,
        published: &CompositionDataV2,
        instances: &HashMap<Uuid, Uuid>,
        collections: &HashMap<Uuid, Uuid>,
    ) -> Result<Self> {
        let mut root = self.parsed(source)?;
        for b in &mut root.bindings {
            b.target = match b.target {
                Target::Fragment(f) => {
                    Target::Fragment(*instances.get(&f).ok_or("missing instance remap")?)
                }
                Target::Collection(g) => {
                    Target::Collection(*collections.get(&g).ok_or("missing group remap")?)
                }
                Target::Composition => Target::Composition,
            }
        }
        root.bindings.sort_by_key(|b| b.target);
        let recipe = serde_json::to_vec(&root).map_err(|_| "motion encoding failed")?;
        if recipe.len() > MAX_RECIPE {
            return Err("remapped recipe too large");
        }
        let result = Self {
            document_revision: published.revision(),
            edit_revision: self.edit_revision,
            recipe,
        };
        result.validate(published)?;
        Ok(result)
    }
}
