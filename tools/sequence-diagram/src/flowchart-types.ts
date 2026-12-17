import type { ICON_NAMES } from './icons.ts';

export type OrbitIconName = (typeof ICON_NAMES)[number];

export type FlowchartDirection = 'TD' | 'TB' | 'BT' | 'LR' | 'RL';

export type NodeShape =
  // 14 classic shapes (shared with corresponding v11+ short names)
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
  | 'trapezoid-alt'
  // Classic ellipse (-text-)
  | 'ellipse'
  // Remaining 39 Mermaid v11.3+ named shapes
  | 'bang'
  | 'browser'
  | 'bucket'
  | 'notch-rect'
  | 'cloud'
  | 'hourglass'
  | 'bolt'
  | 'brace'
  | 'brace-r'
  | 'braces'
  | 'console'
  | 'datastore'
  | 'delay'
  | 'h-cyl'
  | 'lin-cyl'
  | 'curv-trap'
  | 'div-rect'
  | 'doc'
  | 'tri'
  | 'folder'
  | 'fork'
  | 'win-pane'
  | 'f-circ'
  | 'lin-doc'
  | 'lin-rect'
  | 'notch-pent'
  | 'flip-tri'
  | 'sl-rect'
  | 'docs'
  | 'st-rect'
  | 'flag'
  | 'person'
  | 'sm-circ'
  | 'fr-circ'
  | 'bow-rect'
  | 'cross-circ'
  | 'tag-doc'
  | 'tag-rect'
  | 'text'
  // Media shapes (Orbit icon or framed image placeholder)
  | 'icon'
  | 'img';

export type IconForm = 'square' | 'circle' | 'rounded' | 'none';
export type MediaLabelPos = 't' | 'b';

export interface NodeMediaSpec {
  icon?: OrbitIconName | undefined;
  form?: IconForm | undefined;
  pos?: MediaLabelPos | undefined;
  width?: number | undefined;
  height?: number | undefined;
  constraint?: 'on' | 'off' | undefined;
  inlineIcon?: OrbitIconName | undefined;
}

export interface TextSpan {
  text: string;
  bold: boolean;
  italic: boolean;
}

export type FormattedLine = TextSpan[];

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
  maxLineLength?: number | undefined;
  maxNodes?: number | undefined;
  maxEdges?: number | undefined;
  maxSubgraphs?: number | undefined;
  maxSubgraphDepth?: number | undefined;
  maxLabelLength?: number | undefined;
  maxRanks?: number | undefined;
  maxDummyNodes?: number | undefined;
  maxLayoutWork?: number | undefined;
}

export interface FlowchartLimits {
  maxBytes: number;
  maxLines: number;
  maxLineLength: number;
  maxNodes: number;
  maxEdges: number;
  maxSubgraphs: number;
  maxSubgraphDepth: number;
  maxLabelLength: number;
  maxRanks: number;
  maxDummyNodes: number;
  maxLayoutWork: number;
}

export interface FlowchartConfig {
  curve: EdgeRoutingStyle | null;
  stepNumbers: boolean;
  stepDuration: number | null;
  markdownAutoWrap: boolean;
}

export interface FlowNode {
  id: string;
  label: string;
  isMarkdown: boolean;
  hasExplicitLabel: boolean;
  shape: NodeShape;
  declared: boolean;
  subgraphId: string | null;
  classes: string[];
  media?: NodeMediaSpec | undefined;
  order: number;
}

export interface FlowEdge {
  index: number;
  id: string | null;
  from: string;
  to: string;
  lineStyle: EdgeLineStyle;
  startHead: EdgeHead;
  endHead: EdgeHead;
  label: string | null;
  isMarkdown: boolean;
  minLen: number;
  fromIsSubgraph: boolean;
  toIsSubgraph: boolean;
  classes: string[];
  curve: EdgeRoutingStyle | null;
  animate: boolean;
  animation: 'fast' | 'slow' | null;
  step: number | null;
}

export interface FlowSubgraph {
  id: string;
  title: string;
  titleIsMarkdown: boolean;
  parentId: string | null;
  direction: FlowchartDirection | null;
  collapsed: boolean;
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
  title: string | null;
  accTitle: string | null;
  accDescr: string | null;
  config: FlowchartConfig;
  nodes: FlowNode[];
  edges: FlowEdge[];
  subgraphs: FlowSubgraph[];
  classDefs: Map<string, ClassDefStyle>;
}

export interface Point {
  x: number;
  y: number;
}

export interface RectBox {
  x: number;
  y: number;
  width: number;
  height: number;
}

export interface LayoutNode {
  node: FlowNode;
  x: number;
  y: number;
  width: number;
  height: number;
  lines: string[];
  formattedLines: FormattedLine[];
  textBox: RectBox | null;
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
  titleFormattedLines: FormattedLine[];
  collapsed: boolean;
  collapsedCount: number;
}

export interface LayoutEdgeLabel {
  x: number;
  y: number;
  width: number;
  height: number;
  lines: string[];
  formattedLines: FormattedLine[];
  step: number | null;
}

export interface LayoutEdge {
  edge: FlowEdge;
  points: Point[];
  isBackEdge: boolean;
  isSelfLoop: boolean;
  parallelOffset: number;
  label: LayoutEdgeLabel | null;
  tone: OrbitTone | null;
  routing: EdgeRoutingStyle | null;
}

export interface LaidOutFlowchart {
  direction: FlowchartDirection;
  title: string | null;
  titleLines: string[];
  titleY: number;
  configCurve: EdgeRoutingStyle | null;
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
