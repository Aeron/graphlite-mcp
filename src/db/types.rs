use std::collections::BTreeMap;

use clap::ValueEnum;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};

/// Kind of a code symbol node.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Deserialize,
    Serialize,
    Display,
    EnumString,
    JsonSchema,
    ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[value(rename_all = "snake_case")]
#[schemars(description = "Code symbol kind.")]
pub enum NodeKind {
    /// Synthetic node representing a source file.
    #[schemars(description = "Synthetic source file node.")]
    File,
    /// Free function.
    Fn,
    /// Method defined inside an impl block or class.
    #[schemars(description = "Method in impl block or class.")]
    Method,
    /// Struct, record, or dataclass.
    Struct,
    /// Enum or sum type.
    Enum,
    /// Rust trait.
    Trait,
    /// Go or Java interface.
    Interface,
    /// Python or Java class.
    Class,
    /// Rust/Go module or Python package node.
    Mod,
    /// Compile-time constant.
    Const,
    /// Variable declaration.
    Var,
    /// Type alias.
    Type,
    /// Unclassified or language-specific node.
    Unknown,
}

/// Kind of a directed edge between two nodes.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    Deserialize,
    Serialize,
    Display,
    EnumString,
    JsonSchema,
    ValueEnum,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
#[value(rename_all = "snake_case")]
#[schemars(description = "Directed graph edge kind.")]
pub enum EdgeKind {
    /// Parent scope contains a child symbol (file -> top-level, struct -> method).
    #[schemars(
        description = "Parent scope to child symbol (file to top-level symbol, struct to method)."
    )]
    Contains,
    /// File imports or uses another module/path.
    #[schemars(description = "File to raw import path.")]
    Imports,
    /// Function or method directly invokes another.
    #[schemars(description = "Caller to callee (inferred).")]
    Calls,
}

impl EdgeKind {
    /// Returns certainty implied by the edge category.
    pub fn confidence(self) -> Confidence {
        match self {
            Self::Contains | Self::Imports => Confidence::Extracted,
            Self::Calls => Confidence::Inferred,
        }
    }
}

/// Source language of a file.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, Deserialize, Display, EnumString, JsonSchema, ValueEnum,
)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
#[value(rename_all = "lowercase")]
#[schemars(description = "Source language.")]
pub enum Language {
    Rust,
    Go,
    Python,
}

/// Indicates certainty of an extracted relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Display)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Confidence {
    /// Explicitly present in the source (import statement, direct declaration).
    Extracted,
    /// Reasonable deduction; may be wrong for polymorphic dispatch.
    Inferred,
}

/// A code symbol projection returned by graph queries.
#[derive(Debug, Clone)]
pub struct Node {
    /// Row identifier assigned by the database.
    pub id: i64,
    /// Symbol category.
    pub kind: NodeKind,
    /// Fully-qualified name: "{rel_path}::{container}::{name}".
    pub fqn: String,
    /// 1-based line number (0 for synthetic file nodes).
    pub line: i64,
}

/// A symbol node produced by the parser before database assignment.
#[derive(Debug)]
pub struct ParsedNode {
    /// Symbol category.
    pub kind: NodeKind,
    /// Short unqualified name.
    pub name: String,
    /// Fully-qualified name (file-relative).
    pub fqn: String,
    /// 1-based line number.
    pub line: u32,
    /// 0-based column offset.
    pub col: u32,
}

/// A directed edge produced by the parser before database assignment.
#[derive(Debug)]
pub struct ParsedEdge {
    /// FQN of the source node (must match a ParsedNode in the same result).
    pub from_fqn: String,
    /// FQN of the target (may be external or unresolved).
    pub to_fqn: String,
    /// Edge category.
    pub kind: EdgeKind,
}

/// All nodes and edges extracted from a single source file.
#[derive(Debug, Default)]
pub struct ParseResult {
    pub nodes: Vec<ParsedNode>,
    pub edges: Vec<ParsedEdge>,
    pub call_sites: Vec<(String, String)>,
}

/// Node with its computed in/out degree counts.
#[derive(Debug)]
pub struct NodeWithDegree {
    /// The node itself.
    pub node: Node,
    /// Number of outgoing edges from this node.
    pub out_degree: i64,
    /// Number of incoming edges pointing to this node's FQN.
    pub in_degree: i64,
}

/// An edge enriched with source-node information.
#[derive(Debug)]
pub struct EdgeWithNode {
    /// Source node that owns this edge.
    pub from_node: Node,
    /// Edge category.
    pub kind: EdgeKind,
}

/// Bounded list of one-hop edges.
#[derive(Debug)]
pub struct EdgeList<T> {
    pub rows: Vec<T>,
    pub truncated: bool,
}

impl<T> Default for EdgeList<T> {
    fn default() -> Self {
        Self {
            rows: Vec::new(),
            truncated: false,
        }
    }
}

/// Direct in-neighbors and out-neighbors of a single node.
#[derive(Debug, Default)]
pub struct Neighbors {
    /// Edges going out from this node.
    pub outgoing: EdgeList<(String, EdgeKind)>,
    /// Nodes whose edges point to this node's FQN, with their kind.
    pub incoming: EdgeList<EdgeWithNode>,
}

/// Direction to follow during BFS traversal.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema, ValueEnum)]
#[serde(rename_all = "lowercase")]
#[value(rename_all = "lowercase")]
#[schemars(description = "BFS traversal direction.")]
pub enum TraverseDir {
    /// Follow outgoing edges only.
    #[schemars(description = "Outgoing edges only.")]
    #[default]
    Out,
    /// Follow incoming edges only.
    #[schemars(description = "Incoming edges only.")]
    In,
    /// Follow both directions.
    #[schemars(description = "Incoming and outgoing edges.")]
    Both,
}

/// A single node discovered during BFS traversal.
#[derive(Debug)]
pub struct TraverseNode {
    /// The discovered node.
    pub node: Node,
    /// BFS depth (0 = start node).
    pub depth: u32,
}

/// Bounded result of a BFS traversal from a starting node.
#[derive(Debug, Default)]
pub struct TraverseResult {
    /// Discovered nodes, ordered by depth.
    pub nodes: Vec<TraverseNode>,
    /// Traversed edges as (from_fqn, to_fqn, kind).
    pub edges: Vec<(String, String, EdgeKind)>,
    /// Whether either row budget omitted part of the traversal.
    pub truncated: bool,
}

/// Aggregate statistics for the entire code graph.
#[derive(Debug, Serialize)]
pub struct GraphStats {
    /// Freshness of inferred calls relative to committed sites in this snapshot.
    pub calls_current: bool,
    /// Total node count.
    pub total_nodes: i64,
    /// Total edge count.
    pub total_edges: i64,
    /// Number of indexed source files.
    pub total_files: i64,
    /// Node count grouped by language.
    pub nodes_by_language: BTreeMap<String, i64>,
    /// Node count grouped by kind.
    pub nodes_by_kind: BTreeMap<String, i64>,
}
