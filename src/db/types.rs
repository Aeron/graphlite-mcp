use serde::{Deserialize, Serialize};
use strum::{Display, EnumString};

/// Kind of a code symbol node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum NodeKind {
    /// Synthetic node representing a source file.
    File,
    /// Free function.
    Fn,
    /// Method defined inside an impl block or class.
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum EdgeKind {
    /// Parent scope contains a child symbol (file -> top-level, struct -> method).
    Contains,
    /// File imports or uses another module/path.
    Imports,
    /// Type declares it implements a trait or interface.
    Implements,
}

/// Source language of a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Language {
    Rust,
    Go,
    Python,
}

/// Confidence level of an extracted relationship.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Display, EnumString)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum Confidence {
    /// Explicitly present in the source (import statement, direct declaration).
    Extracted,
    /// Reasonable deduction; may be wrong for polymorphic dispatch.
    Inferred,
    /// Ambiguous; flagged for human review.
    Ambiguous,
}

/// A fully-resolved code symbol node stored in the database.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Node {
    /// Row identifier assigned by the database.
    pub id: i64,
    /// Symbol category.
    pub kind: NodeKind,
    /// Short unqualified name (e.g. "insert").
    pub name: String,
    /// Fully-qualified name: "{rel_path}::{container}::{name}".
    pub fqn: String,
    /// Project-relative source file path.
    pub file: String,
    /// 1-based line number (0 for synthetic file nodes).
    pub line: i64,
    /// 0-based column offset.
    pub col: i64,
    /// Source language.
    pub language: Language,
    /// Extraction confidence.
    pub confidence: Confidence,
    /// Unix timestamp (seconds) when this row was last indexed.
    pub indexed_at: i64,
}

/// A directed edge between two nodes stored in the database.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct Edge {
    /// Row identifier.
    pub id: i64,
    /// Source node identifier.
    pub from_id: i64,
    /// FQN of the target node (may be unresolved for external imports).
    pub to_fqn: String,
    /// Edge category.
    pub kind: EdgeKind,
    /// Extraction confidence.
    pub confidence: Confidence,
    /// Unix timestamp (seconds) when this row was last indexed.
    pub indexed_at: i64,
}

/// Metadata row tracking the index state of a single source file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[allow(dead_code)]
pub struct FileEntry {
    /// Project-relative path.
    pub path: String,
    /// Source language.
    pub language: Language,
    /// Unix mtime (seconds) at the time of last index.
    pub mtime: i64,
    /// Unix timestamp (seconds) of the last index run.
    pub indexed_at: i64,
    /// Number of nodes extracted from this file.
    pub node_count: i64,
    /// Number of edges extracted from this file.
    pub edge_count: i64,
}

// --- Parser output types (not stored; produced by the parser, consumed by the indexer) ---

/// A symbol node produced by the parser before database assignment.
#[derive(Debug, Clone)]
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
    /// Extraction confidence.
    pub confidence: Confidence,
}

/// A directed edge produced by the parser before database assignment.
#[derive(Debug, Clone)]
pub struct ParsedEdge {
    /// FQN of the source node (must match a ParsedNode in the same result).
    pub from_fqn: String,
    /// FQN of the target (may be external or unresolved).
    pub to_fqn: String,
    /// Edge category.
    pub kind: EdgeKind,
    /// Extraction confidence.
    pub confidence: Confidence,
}

/// All nodes and edges extracted from a single source file.
#[derive(Debug, Default)]
pub struct ParseResult {
    pub nodes: Vec<ParsedNode>,
    pub edges: Vec<ParsedEdge>,
}

// --- Query result types ---

/// Node with its computed in/out degree counts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NodeWithDegree {
    /// The node itself.
    #[serde(flatten)]
    pub node: Node,
    /// Number of outgoing edges from this node.
    pub out_degree: i64,
    /// Number of incoming edges pointing to this node's FQN.
    pub in_degree: i64,
    /// Sum of out_degree and in_degree.
    pub total_degree: i64,
}

/// An edge enriched with source-node information.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EdgeWithNode {
    /// Source node that owns this edge.
    pub from_node: Node,
    /// Edge target FQN.
    pub to_fqn: String,
    /// Edge category.
    pub kind: EdgeKind,
    /// Extraction confidence.
    pub confidence: Confidence,
}

/// Direct in-neighbors and out-neighbors of a single node.
#[derive(Debug, Default)]
pub struct Neighbors {
    /// Edges going out from this node.
    pub outgoing: Vec<(String, EdgeKind)>,
    /// Nodes whose edges point to this node's FQN, with their kind.
    pub incoming: Vec<(Node, EdgeKind)>,
}

/// Direction to follow during BFS traversal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TraverseDir {
    /// Follow outgoing edges only.
    Out,
    /// Follow incoming edges only.
    In,
    /// Follow both directions.
    Both,
}

impl From<Option<&str>> for TraverseDir {
    fn from(s: Option<&str>) -> Self {
        match s {
            Some("in") => TraverseDir::In,
            Some("both") => TraverseDir::Both,
            _ => TraverseDir::Out,
        }
    }
}

/// A single node discovered during BFS traversal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TraverseNode {
    /// The discovered node.
    #[serde(flatten)]
    pub node: Node,
    /// BFS depth (0 = start node).
    pub depth: u32,
}

/// Result of a BFS traversal from a starting node.
#[derive(Debug)]
pub struct TraverseResult {
    /// FQN of the start node.
    pub start_fqn: String,
    /// All discovered nodes, ordered by depth.
    pub nodes: Vec<TraverseNode>,
    /// All traversed edges as (from_fqn, to_fqn, kind).
    pub edges: Vec<(String, String, EdgeKind)>,
}

/// Aggregate statistics for the entire code graph.
#[derive(Debug, Serialize, Deserialize)]
pub struct GraphStats {
    /// Total node count.
    pub total_nodes: i64,
    /// Total edge count.
    pub total_edges: i64,
    /// Number of indexed source files.
    pub total_files: i64,
    /// Node count grouped by language.
    pub nodes_by_language: Vec<(String, i64)>,
    /// Node count grouped by kind.
    pub nodes_by_kind: Vec<(String, i64)>,
}
