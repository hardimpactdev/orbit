import type { ClassDefStyle, FlowchartDirection, FlowchartLimits, FlowchartRenderOptions, LaidOutFlowchart, LayoutNode, OrbitTone, Point, RectBox } from './flowchart-types.ts';

export type StateDiagramVersion = 'v1' | 'v2';

export type StateKind = 'state' | 'start' | 'end' | 'choice' | 'fork' | 'join';

export type StateNoteSide = 'left' | 'right';

export type StateLimits = FlowchartLimits;

export type StateRenderOptions = FlowchartRenderOptions;

export interface StateNode {
  id: string;
  title: string;
  hasExplicitTitle: boolean;
  descriptions: string[];
  kind: StateKind;
  parentRegionId: string | null;
  declared: boolean;
  classes: string[];
  order: number;
  line: number;
}

export interface StateRegion {
  id: string;
  compositeId: string;
  index: number;
  direction: FlowchartDirection | null;
  stateIds: string[];
  childCompositeIds: string[];
  line: number;
}

export interface StateComposite {
  id: string;
  title: string;
  parentRegionId: string | null;
  direction: FlowchartDirection | null;
  regions: StateRegion[];
  classes: string[];
  order: number;
  line: number;
}

export interface StateTransition {
  index: number;
  from: string;
  fromIsComposite: boolean;
  to: string;
  toIsComposite: boolean;
  label: string | null;
  line: number;
}

export interface StateNote {
  index: number;
  target: string;
  targetIsComposite: boolean;
  side: StateNoteSide;
  lines: string[];
  parentRegionId: string | null;
  line: number;
}

export interface ParsedStateDiagram {
  version: StateDiagramVersion;
  direction: FlowchartDirection;
  title: string | null;
  states: StateNode[];
  composites: StateComposite[];
  transitions: StateTransition[];
  notes: StateNote[];
  classDefs: Map<string, ClassDefStyle>;
}

export interface StateNodeMeta {
  kind: StateKind;
  title: string;
  titleLines: string[];
  descriptionLines: string[];
  titleLineH: number;
  descLineH: number;
  descGap: number;
  horizontalBar: boolean;
  displayId: string;
  flowDirection: FlowchartDirection;
  isNote?: boolean | undefined;
}

export interface LayoutStateDivider {
  compositeId: string;
  x1: number;
  y1: number;
  x2: number;
  y2: number;
}

export interface LayoutStateNote {
  note: StateNote;
  x: number;
  y: number;
  width: number;
  height: number;
  lines: string[];
  textBox: RectBox;
  connector: Point[];
  tone: OrbitTone;
}

export interface LaidOutStateDiagram {
  flowchart: LaidOutFlowchart;
  nodeMeta: Map<string, StateNodeMeta>;
  hiddenRegionIds: Set<string>;
  compositeDisplayIds: Map<string, string>;
  dividers: LayoutStateDivider[];
  notes: LayoutStateNote[];
  width: number;
  height: number;
  direction: FlowchartDirection;
}

export interface RenderedStateDiagram {
  svg: string;
  width: number;
  height: number;
  direction: FlowchartDirection;
  stateCount: number;
  transitionCount: number;
  compositeCount: number;
  noteCount: number;
}

export type StateLayoutNode = LayoutNode;
