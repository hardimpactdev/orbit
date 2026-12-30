// A form in the real page: what its rows show, and the exact body that touching one of them leaves.

import { afterAll, afterEach, beforeAll, describe, expect, test } from "bun:test";
import { GlobalRegistrator } from "@happy-dom/global-registrator";
import type { Root } from "react-dom/client";

import { createDraft, DEFAULT_OWNER_KEY, useApiPanelStore } from "../src/store/apiStore";

/** Fields as an earlier version could save them, typed as text: each would come out different when
 * it is decoded and encoded again, or shares its name with another. */
const FIELDS = [
  "msg=first%0Asecond",
  "win=one%0D%0Atwo",
  "city=Orl%E9ans",
  "q=a%20b",
  "q=a+b",
  "q=a%20b",
  "flag",
  "empty=",
  "=%7e",
  "=",
];
const BODY = FIELDS.join("&");

let act: typeof import("react").act;
let root: Root | null = null;

beforeAll(() => {
  GlobalRegistrator.register({ url: "https://panel.test/" });
  (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT = true;
});
afterEach(async () => {
  await act(async () => root?.unmount());
  root = null;
});
afterAll(async () => {
  delete (globalThis as { IS_REACT_ACT_ENVIRONMENT?: boolean }).IS_REACT_ACT_ENVIRONMENT;
  await GlobalRegistrator.unregister();
});

/** Opens the page on a request with this form. */
async function open(body: string): Promise<void> {
  const draft = { ...createDraft("https://app.test/form"), method: "POST", body };
  useApiPanelStore.setState({
    activeOwnerKey: DEFAULT_OWNER_KEY,
    context: { ownerKey: DEFAULT_OWNER_KEY },
    bridge: null,
    byOwner: {
      [DEFAULT_OWNER_KEY]: { tabs: [{ ...draft, bodyMode: "form" }], activeTabId: draft.id },
    },
    results: {},
  });
  const [react, { createRoot }, { ApiPanel }] = await Promise.all([
    import("react"),
    import("react-dom/client"),
    import("../src/components/ApiPanel"),
  ]);
  act = react.act;
  const page = document.body.appendChild(document.createElement("div"));
  root = createRoot(page);
  await act(async () => root!.render(<ApiPanel />));
  const tab = [...document.querySelectorAll('[role="tab"]')].find((t) => t.textContent === "Body");
  await click(tab!);
}

type Field = HTMLInputElement | HTMLTextAreaElement;
const all = <T extends Element>(selector: string) => [...document.querySelectorAll<T>(selector)];
const boxes = () => all<HTMLInputElement>('input[type="checkbox"]');
const names = () => all<Field>('[aria-label="Field name"]');
const values = () => all<Field>('[aria-label="Field value"]');
const button = (label: string) => all<HTMLButtonElement>(`button[aria-label="${label}"]`);
const body = () => useApiPanelStore.getState().byOwner[DEFAULT_OWNER_KEY]!.tabs[0]!.body;
const click = (element: Element) => act(async () => (element as HTMLElement).click());

/** Leaves `text` in a field, as typing or pasting does. */
const fill = (field: Field, text: string) =>
  act(async () => {
    const { set } = Object.getOwnPropertyDescriptor(Object.getPrototypeOf(field), "value")!;
    set!.call(field, text);
    field.dispatchEvent(new Event("input", { bubbles: true }));
  });

const press = (field: Field, init: KeyboardEventInit = {}) => {
  const event = new KeyboardEvent("keydown", {
    key: "Enter",
    bubbles: true,
    cancelable: true,
    ...init,
  });
  field.dispatchEvent(event);
  return event.defaultPrevented;
};

/** `FIELDS`, with one in another form or left out. */
const but = (index: number, field?: string) =>
  FIELDS.flatMap((other, at) => (at !== index ? [other] : field === undefined ? [] : [field]));

describe("the rows of a saved form", () => {
  test("a field that goes off and on again comes back byte for byte", async () => {
    await open(BODY);
    expect(boxes()).toHaveLength(FIELDS.length);
    for (const index of FIELDS.keys()) {
      await click(boxes()[index]!);
      expect(body()).toBe(but(index).join("&"));
      await click(boxes()[index]!);
      expect(body()).toBe(BODY);
    }
    // All off, then on again from the last to the first.
    for (const box of boxes()) await click(box);
    expect(body()).toBe("");
    for (const index of [...FIELDS.keys()].reverse()) await click(boxes()[index]!);
    expect(body()).toBe(BODY);
  });

  test("editing, adding and removing a row changes nothing in the others", async () => {
    await open(BODY);
    for (const index of FIELDS.keys()) {
      const before = values()[index]!.value;
      await fill(values()[index]!, `${before}!`);
      const edited = body().split("&");
      expect(edited.toSpliced(index, 1)).toEqual(but(index));
      expect(edited[index]).toEndWith("%21");
      // What was typed is taken back: the field is the one that was saved.
      await fill(values()[index]!, before);
      expect(body()).toBe(BODY);
    }
    await click(button("Add field")[0]!);
    expect(body()).toBe(BODY);
    await fill(names().at(-1)!, "team");
    await fill(values().at(-1)!, "R&D #1");
    expect(body()).toBe(`${BODY}&team=R%26D+%231`);
    await click(button("Remove field").at(-1)!);
    await click(button("Remove field")[3]!);
    expect(body()).toBe(but(3).join("&"));
  });

  test("a new name leaves the bytes of its value alone", async () => {
    await open("city=Orl%E9ans&win=one%0D%0Atwo");
    await fill(names()[0]!, "town");
    expect(body()).toBe("town=Orl%E9ans&win=one%0D%0Atwo");
  });

  test("line breaks in a value are shown and kept, as they were", async () => {
    await open("msg=first%0Asecond&win=one%0D%0Atwo&new=");
    expect(values().map((field) => field.value)).toEqual(["first\nsecond", "one\ntwo", ""]);
    await fill(values()[0]!, "first\nseconds");
    expect(body()).toBe("msg=first%0Aseconds&win=one%0D%0Atwo&new=");
    await fill(values()[1]!, "one\ntwo\nthree");
    expect(body()).toBe("msg=first%0Aseconds&win=one%0D%0Atwo%0D%0Athree&new=");
    await fill(values()[2]!, "a\nb");
    expect(body()).toBe("msg=first%0Aseconds&win=one%0D%0Atwo%0D%0Athree&new=a%0Ab");
  });

  test("Enter alone adds no line; only a form's values can have more than one", async () => {
    await open("msg=first");
    expect(values()[0]!.tagName).toBe("TEXTAREA");
    expect(press(values()[0]!)).toBe(true);
    expect(press(values()[0]!, { shiftKey: true })).toBe(false);
    expect(press(values()[0]!, { isComposing: true })).toBe(false);
    expect(names()[0]!.tagName).toBe("INPUT");
    await click(all('[role="tab"]')[0]!);
    const headers = all<Field>('[aria-label="Header value"]');
    expect(headers.map((field) => field.tagName)).toEqual(["INPUT", "INPUT"]);
  });
});
