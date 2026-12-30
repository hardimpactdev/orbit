// The row of one AI provider: its part of the tokens, by its models.
import { sum, type History, type Measure } from "./history";
import { changed, count, percent, tokens } from "./words";
import { listed, MORE_LINES, type Track } from "./tracks";

export function tokensOf(history: History, provider: string): Track | undefined {
  const models = history.models.filter((model) => model.provider === provider);
  if (!models.length) return undefined;
  const total = sum(models.map((model) => model.total ?? 0))!;
  const before = models.some((model) => model.before === undefined) ? undefined : sum(models.map((model) => model.before!));
  const values = history.starts.map((_, at) => (models[0]!.values[at] === undefined ? undefined : sum(models.map((model) => model.values[at] ?? 0))));
  const of = (measure: Measure, at?: number) => (at === undefined ? measure.total : measure.values[at]);
  const say = (value: number | undefined) => (value === undefined ? "–" : tokens(value));
  return {
    id: "tokens",
    label: "Tokens spent",
    page: "AI router",
    value: (at) => say(at === undefined ? total : values[at]),
    change: { change: changed(total, before), tone: "neutral" },
    words: (at) => {
      const all = of(history.tokens, at);
      const own = at === undefined ? total : values[at];
      return { text: all && own !== undefined ? `${percent(own / all)} of all` : "" };
    },
    form: "columns",
    values,
    parts: models.map((model) => ({ key: `model:${model.id}`, name: model.id, values: model.values })),
    peak: tokens,
    entries: (at, pointed) =>
      listed(
        models,
        MORE_LINES,
        pointed,
        (model) => ({ key: `model:${model.id}`, name: model.id, value: say(of(model, at)), ...(at === undefined && { note: changed(model.total, model.before) }) }),
        (rest) => ({ value: tokens(sum(rest.map((model) => of(model, at) ?? 0))!) }),
        "models",
      ),
    summary: `${say(total)} tokens of ${count(models.length)} models: ${models.map((model) => `${model.id} ${say(model.total)}`).join(", ")}.`,
  };
}
