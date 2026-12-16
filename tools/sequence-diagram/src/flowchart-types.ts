export type FlowchartDirection = 'TD' | 'TB' | 'BT' | 'LR' | 'RL';

export type NodeShape =
  | 'rect'
  | 'rounded'
  | 'stadium'
  | 'subroutine'
  | 'cylinder'
  | 'circle'
  | 'double-circle'
  | 'asymmetric'
  | 'diamond'
  | 'hexagon'
  | 'parallelogram'
  | 'parallelogram-alt'
  | 'trapezoid'
  | 'trapezoid-alt';

export type EdgeLineStyle = 'solid' | 'dotted' | 'thick' | 'invisible';

export type EdgeHead = 'none' | 'arrow' | 'circle' | 'cross';

export type OrbitTone = 'gray' | 'blue' | 'green' | 'amber' | 'purple' | 'indigo' | 'teal' | 'red';

export type EdgeRoutingStyle = 'orthogonal' | 'curved';
export type DecisionNodeStyle = 'card' | 'diamond';
export type NodeColorMode = 'role' | 'neutral' | 'classDef';
export type CanvasStyle = 'grid' | 'transparent';
export type NodeElevationStyle = 'elevated' | 'flat';
export type OutcomeLabelStyle = 'solid' | 'outline';

export interface FlowchartRenderOptions {
  edgeStyle?: EdgeRoutingStyle | undefined;
  decisionStyle?: DecisionNodeStyle | undefined;
  colorMode?: NodeColorMode | undefined;
  canvasMode?: CanvasStyle | undefined;
  nodeStyle?: NodeElevationStyle | undefined;
  outcomeLabelStyle?: OutcomeLabelStyle | undefined;
  maxBytes?: number | undefined;
  maxLines?: number | undefined;
  maxNodes?: number | undefined;
  maxEdges?: number | undefined;
  maxSubgraphs?: number | undefined;
}

export interface FlowchartLimits {
  maxBytes: number;
  maxLines: number;
  maxNodes: number;
  maxEdges: number;
  maxSubgraphs: number;
}

export interface FlowNode {
  id: string;
  label: string;
  shape: NodeShape;
  declared: boolean;
  subgraphId: string | null;
  classes: string[];
  order: number;
}

export interface FlowEdge {
  index: number;
  from: string;
  to: string;
  lineStyle: EdgeLineStyle;
  startHead: EdgeHead;
  endHead: EdgeHead;
  label: string | null;
  minLen: number;
  fromIsSubgraph: boolean;
  toIsSubgraph: boolean;
}

export interface FlowSubgraph {
  id: string;
  title: string;
  parentId: string | null;
  direction: FlowchartDirection | null;
  nodeIds: string[];
  childSubgraphIds: string[];
  order: number;
}

export interface ClassDefStyle {
  name: string;
  props: Record<string, string>;
  tone: OrbitTone | null;
}

export interface ParsedFlowchart {
  keyword: 'flowchart' | 'graph';
  direction: FlowchartDirection;
  nodes: FlowNode[];
  edges: FlowEdge[];
  subgraphs: FlowSubgraph[];
  classDefs: Map<string, ClassDefStyle>;
}

export interface Point {
  x: number;
  y: number;
}

export interface LayoutNode {
  node: FlowNode;
  x: number;
  y: number;
  width: number;
  height: number;
  lines: string[];
  tone: OrbitTone;
  decisionKind: 'card' | 'diamond' | null;
  rank: number;
}

export interface LayoutSubgraph {
  subgraph: FlowSubgraph;
  x: number;
  y: number;
  width: number;
  height: number;
  depth: number;
  titleLines: string[];
}

export interface LayoutEdgeLabel {
  x: number;
  y: number;
  width: number;
  height: number;
  lines: string[];
}

export interface LayoutEdge {
  edge: FlowEdge;
  points: Point[];
  isBackEdge: boolean;
  isSelfLoop: boolean;
  parallelOffset: number;
  label: LayoutEdgeLabel | null;
  tone: OrbitTone | null;
}

export interface LaidOutFlowchart {
  direction: FlowchartDirection;
  width: number;
  height: number;
  nodes: LayoutNode[];
  edges: LayoutEdge[];
  subgraphs: LayoutSubgraph[];
}

export interface RenderedFlowchart {
  svg: string;
  width: number;
  height: number;
  direction: FlowchartDirection;
  nodeCount: number;
  edgeCount: number;
  subgraphCount: number;
}
