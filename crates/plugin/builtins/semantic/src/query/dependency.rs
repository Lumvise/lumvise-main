//! Dependency response presentation. Storage owns coherent record selection;
//! this module owns breadth-first budgets, cycle/repeat markers and missing-node views.
use super::{
    active_relationships, children_by_parent, collect_descendants, invalid_input, is_active,
    structural_depth,
};
use crate::{
    models::{DEFAULT_DEPENDENCY_DEPTH, SemanticElement, SemanticRelationship},
    parse, require_non_empty, serialize_response, storage,
};
use lumvise_contracts::{
    RelationshipTreeBranchV2, RelationshipTreeNodeV2, RelationshipTreeRequestV2,
    RelationshipTreeResponseV2, SemanticElementV2, SemanticRelationshipV2,
};
use lumvise_plugin_sdk::{PluginContext, PluginError};
use serde_json::Value;
use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

// About 1 KB per emitted node: 300 keeps a hub's direct dependents in roughly 0.3 MB.
pub(crate) const DEFAULT_DEPENDENCY_NODE_BUDGET: usize = 300;
pub(crate) const MAX_DEPENDENCY_NODE_BUDGET: usize = 20000;

pub(crate) fn dependency_tree(
    input: Value,
    context: &mut PluginContext<'_>,
) -> Result<Value, PluginError> {
    let request: RelationshipTreeRequestV2 = parse(input, "semantic dependency tree input")?;
    require_non_empty(&request.semantic_element_id, "semantic_element_id")?;
    let direction = dependency_direction(request.direction.as_deref())?;
    let max_depth = structural_depth(request.max_depth, DEFAULT_DEPENDENCY_DEPTH)?;
    let max_nodes = dependency_node_budget(request.max_nodes)?;
    let include_descendants = request.include_descendants.unwrap_or(true);
    let include_inactive = request.include_inactive.unwrap_or(false);
    let snapshot = storage::dependency_snapshot::<SemanticElement, SemanticRelationship>(
        context,
        &request.semantic_element_id,
        direction.as_str(),
        max_depth,
        include_descendants,
        include_inactive,
    )?;
    let total_nodes = snapshot.scope_element_count.ok_or_else(|| {
        invalid_input(
            "missing scope_element_count",
            "dependency scoped result count",
        )
    })?;
    let mut elements = snapshot.elements;
    elements.retain(|element| include_inactive || is_active(element));
    let root = elements
        .iter()
        .find(|element| element.semantic_element_id == request.semantic_element_id)
        .cloned()
        .ok_or_else(|| invalid_input(&request.semantic_element_id, "existing semantic element"))?;
    let relationships = active_relationships(snapshot.relationships);
    let descendants = children_by_parent(&relationships);
    let by_id = elements
        .into_iter()
        .map(|element| (element.semantic_element_id.clone(), element))
        .collect::<HashMap<_, _>>();
    let scope = DependencyScope {
        by_id,
        outgoing: relationship_adjacency(&relationships, true),
        incoming: relationship_adjacency(&relationships, false),
        relationships,
        descendants,
        include_descendants,
        max_depth,
    };
    let mut traversal = DependencyTraversal {
        expanded: HashSet::new(),
        remaining_nodes: max_nodes - 1,
        truncated_at_depth: None,
    };
    let root_node = dependency_tree_root(
        &request.semantic_element_id,
        direction,
        &mut traversal,
        &scope,
    );
    serialize_response(RelationshipTreeResponseV2 {
        project_root: root.project_root,
        semantic_element_id: request.semantic_element_id,
        direction: direction.as_str().into(),
        total_nodes,
        max_depth: scope.max_depth,
        truncated: traversal.truncated_at_depth.is_some(),
        truncated_at_depth: traversal.truncated_at_depth,
        root: root_node,
        commit_version: snapshot.commit_version,
        published_at: snapshot.published_at,
    })
}

#[derive(Clone, Copy)]
enum Direction {
    Dependencies,
    Dependents,
    Both,
}

impl Direction {
    fn as_str(self) -> &'static str {
        match self {
            Self::Dependencies => "dependencies",
            Self::Dependents => "dependents",
            Self::Both => "both",
        }
    }
    fn dependencies(self) -> bool {
        matches!(self, Self::Dependencies | Self::Both)
    }
    fn dependents(self) -> bool {
        matches!(self, Self::Dependents | Self::Both)
    }
}

struct DependencyScope {
    by_id: HashMap<String, SemanticElement>,
    relationships: Vec<SemanticRelationship>,
    outgoing: HashMap<String, Vec<usize>>,
    incoming: HashMap<String, Vec<usize>>,
    descendants: HashMap<String, Vec<String>>,
    include_descendants: bool,
    max_depth: usize,
}

struct DependencyTraversal {
    expanded: HashSet<String>,
    remaining_nodes: usize,
    truncated_at_depth: Option<usize>,
}

fn relationship_identity(relationship: &SemanticRelationship) -> (String, String, String, String) {
    (
        relationship.source_element_id.clone(),
        relationship.target_element_id.clone(),
        relationship.relationship_kind.clone(),
        relationship.label.clone(),
    )
}

fn dependency_direction(value: Option<&str>) -> Result<Direction, PluginError> {
    match value.unwrap_or("both") {
        "dependencies" => Ok(Direction::Dependencies),
        "dependents" => Ok(Direction::Dependents),
        "both" => Ok(Direction::Both),
        other => Err(invalid_input(other, "dependencies, dependents, or both")),
    }
}

fn dependency_node_budget(value: Option<usize>) -> Result<usize, PluginError> {
    let budget = value.unwrap_or(DEFAULT_DEPENDENCY_NODE_BUDGET);
    if (1..=MAX_DEPENDENCY_NODE_BUDGET).contains(&budget) {
        return Ok(budget);
    }
    Err(invalid_input(
        &budget.to_string(),
        &format!("max_nodes from 1 through {MAX_DEPENDENCY_NODE_BUDGET}"),
    ))
}

fn dependency_tree_root(
    element_id: &str,
    direction: Direction,
    traversal: &mut DependencyTraversal,
    scope: &DependencyScope,
) -> RelationshipTreeNodeV2 {
    let mut root = dependency_node(element_id, traversal, scope);
    let mut frontier = VecDeque::from([(&mut root, 0, direction, HashSet::new())]);
    while let Some((node, depth, direction, mut path)) = frontier.pop_front() {
        if node.repeat_of.is_some() || depth >= scope.max_depth {
            continue;
        }
        if !scope.by_id.contains_key(&node.element.semantic_element_id) {
            continue;
        }
        path.insert(node.element.semantic_element_id.clone());
        expand_dependency_children(node, direction, depth, &path, traversal, scope);
        for branch in node.dependencies.iter_mut().chain(&mut node.dependents) {
            frontier.push_back((&mut branch.node, depth + 1, Direction::Both, path.clone()));
        }
    }
    root
}

fn dependency_node(
    element_id: &str,
    traversal: &mut DependencyTraversal,
    scope: &DependencyScope,
) -> RelationshipTreeNodeV2 {
    let repeated = !traversal.expanded.insert(element_id.to_owned());
    let element = scope.by_id.get(element_id);
    RelationshipTreeNodeV2 {
        element: element.map_or_else(
            || missing_element(element_id),
            |element| element.view(element.parent_element_id.clone()),
        ),
        dependencies: Vec::new(),
        dependents: Vec::new(),
        repeat_of: repeated.then(|| element_id.to_owned()),
        children_truncated: false,
    }
}

fn expand_dependency_children(
    node: &mut RelationshipTreeNodeV2,
    direction: Direction,
    depth: usize,
    path: &HashSet<String>,
    traversal: &mut DependencyTraversal,
    scope: &DependencyScope,
) {
    if direction.dependencies() {
        node.dependencies = dependency_branches(node, true, depth, path, traversal, scope);
    }
    if direction.dependents() {
        node.dependents = dependency_branches(node, false, depth, path, traversal, scope);
    }
}

fn dependency_branches(
    parent: &mut RelationshipTreeNodeV2,
    outgoing: bool,
    depth: usize,
    path: &HashSet<String>,
    traversal: &mut DependencyTraversal,
    scope: &DependencyScope,
) -> Vec<RelationshipTreeBranchV2> {
    let ids = dependency_scope_ids(&parent.element.semantic_element_id, scope);
    let mut seen = BTreeSet::new();
    let adjacency = if outgoing {
        &scope.outgoing
    } else {
        &scope.incoming
    };
    let mut candidates = ids
        .iter()
        .flat_map(|id| adjacency.get(id).into_iter().flatten().copied())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    // Choose the first expansion in breadth-first order, before walking any subtree.
    candidates.sort_by_key(|index| {
        let relationship = &scope.relationships[*index];
        if outgoing {
            &relationship.target_element_id
        } else {
            &relationship.source_element_id
        }
    });
    let mut branches = Vec::new();
    for index in candidates {
        let relationship = &scope.relationships[index];
        if !seen.insert(relationship_identity(relationship)) {
            continue;
        }
        if traversal.remaining_nodes == 0 {
            parent.children_truncated = true;
            traversal.truncated_at_depth.get_or_insert(depth + 1);
            break;
        }
        let next = if outgoing {
            &relationship.target_element_id
        } else {
            &relationship.source_element_id
        };
        traversal.remaining_nodes -= 1;
        branches.push(RelationshipTreeBranchV2 {
            relationship: relationship_view(relationship),
            node: dependency_node(next, traversal, scope),
            cycle: path.contains(next),
        });
    }
    branches
}

fn dependency_scope_ids(element_id: &str, scope: &DependencyScope) -> HashSet<String> {
    let mut ids = HashSet::from([element_id.to_owned()]);
    if scope.include_descendants {
        collect_descendants(element_id, &scope.descendants, &mut ids);
    }
    ids
}

fn relationship_adjacency(
    relationships: &[SemanticRelationship],
    outgoing: bool,
) -> HashMap<String, Vec<usize>> {
    let mut adjacency = HashMap::<String, Vec<usize>>::new();
    for (index, relationship) in relationships.iter().enumerate() {
        let id = if outgoing {
            &relationship.source_element_id
        } else {
            &relationship.target_element_id
        };
        adjacency.entry(id.clone()).or_default().push(index);
    }
    adjacency
}

fn relationship_view(relationship: &SemanticRelationship) -> SemanticRelationshipV2 {
    SemanticRelationshipV2 {
        source_element_id: relationship.source_element_id.clone(),
        target_element_id: relationship.target_element_id.clone(),
        relationship_kind: relationship.relationship_kind.clone(),
        label: relationship.label.clone(),
        target_label: relationship
            .metadata
            .get("target_label")
            .and_then(Value::as_str)
            .map(str::to_owned),
        target_locator: relationship
            .metadata
            .get("target_locator")
            .and_then(Value::as_str)
            .map(str::to_owned),
        project_root: None,
        lifecycle: None,
        metadata: None,
    }
}

fn missing_element(id: &str) -> SemanticElementV2 {
    SemanticElementV2 {
        semantic_element_id: id.to_owned(),
        element_kind: "missing".into(),
        name: id.to_owned(),
        path: String::new(),
        parent_element_id: None,
        start_line: None,
        end_line: None,
        project_root: None,
        semantic_source_id: None,
        content_fingerprint: None,
        lifecycle: None,
        metadata: None,
    }
}
