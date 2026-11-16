// Shared by the browser API and the layout's Node-based regression tests, without browser imports.
export interface GraphNode {
  id: string;
  type: string;
  owner: string | null;
  facts: number;
  /** Open proposals that change it. */
  pending: string[];
}

export interface GraphEdge {
  from: string;
  to: string;
  predicate: string;
  /** The proposal this link exists in only, when it hasn't reached main. */
  pending: string | null;
}

export interface Graph {
  nodes: GraphNode[];
  edges: GraphEdge[];
}
