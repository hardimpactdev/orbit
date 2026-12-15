export type Arrow = '-->>' | '->>' | '--x' | '-x' | '--)' | '-)';

export type DiagramStatus = 'reviewed' | 'draft' | null;

export interface LaneMeta {
  icon?: string | undefined;
  pill?: string | undefined;
  tone: string;
}

export interface Lane extends LaneMeta {
  id: string;
  title: string;
  sub: string;
}

export interface MessageRow {
  kind: 'msg';
  from: string;
  to: string;
  arrow: Arrow;
  text: string;
  info?: string | undefined;
}

export interface NoteRow {
  kind: 'note';
  lanes: string[];
  text: string;
  info?: string | undefined;
}

export type DiagramRow = MessageRow | NoteRow;

export interface FrameSection {
  at: number;
  word: 'else' | 'and';
  label: string;
  y?: number | undefined;
}

export interface Frame {
  type: 'alt' | 'loop' | 'opt' | 'par';
  label: string;
  start: number;
  end: number;
  sections: FrameSection[];
  depth: number;
  y1?: number | undefined;
  y2?: number | undefined;
}

export interface ParseLimits {
  maxBytes: number;
  maxLines: number;
  maxParticipants: number;
  maxSteps: number;
}

export interface ParsedDiagram {
  lanes: Lane[];
  rows: DiagramRow[];
  frames: Frame[];
  numbered: boolean;
  status: DiagramStatus;
}

export interface RenderedStep {
  index: number;
  number: number | null;
  kind: 'msg' | 'note';
  main: string;
  detail: string | null;
  info: string | null;
  from: string | null;
  to: string | null;
  lanes: string[] | null;
}

export interface RenderedDiagram {
  svg: string;
  steps: RenderedStep[];
  width: number;
  height: number;
  lanes: Lane[];
  status: DiagramStatus;
}
