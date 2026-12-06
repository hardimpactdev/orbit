import { assertEquals } from "jsr:@std/assert@1";
import {
    capturedArgv,
    publicTail,
    readPublicTail,
    redactText,
    redactValue,
} from "../../_lib/public_output.ts";

const encoder = new TextEncoder();
const corpus = [
    "plain output\n",
    "https://user:pw@example.test/x token=abc",
    "-----BEGIN PRIVATE KEY-----\nabc\n-----END PRIVATE KEY-----\nok",
    "-----BEGIN RSA KEY-----\nunterminated",
    "trailing -----END PRIVATE KEY----- after",
    "ghp_" + "a".repeat(20) + " github_pat_" + "b".repeat(22),
    "MODEL_KEY=" + "a1".repeat(32) + " next",
    "head " + "c".repeat(64) + "x and " + "d".repeat(64),
    "\x1b[31mred\x1b[0m Authorization: Basic abc\nProxy-Authorization: x",
    "Bearer abc.def-ghi and bearer zzz",
    '{"api_key": "value", "name": "public", \'SECRET\'=\'q\'}',
    "DB_PASSWORD=hunter2 APP_KEYS: base64:xyz PATH=/usr/bin",
    "café TOKEN=ünïcode 漢字",
];

// The outputs of task-turn public_output.py (0c334f1cb9) for this corpus, frozen when the script was deleted.
const expected = [
    "plain output\n",
    "https://[REDACTED]@example.test/x token=[REDACTED]",
    "[REDACTED]\nok",
    "[REDACTED]",
    " after",
    "[REDACTED] [REDACTED]",
    "MODEL_KEY=[REDACTED] next",
    "head ccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccx and [REDACTED]",
    "red Authorization: [REDACTED]\nProxy-Authorization: [REDACTED]",
    "Bearer [REDACTED] and Bearer [REDACTED]",
    '{"api_key": [REDACTED], "name": "public", \'SECRET\'=[REDACTED]}',
    "DB_PASSWORD=[REDACTED] APP_KEYS: [REDACTED] PATH=/usr/bin",
    "café TOKEN=[REDACTED] 漢字",
];

Deno.test("the text rule keeps the retired public_output.py results", () => {
    assertEquals(corpus.map((text) => redactText(text)), expected);
});

Deno.test("known values are replaced whole in one pass, longest first", () => {
    assertEquals(
        redactText("a private-value-long b private-value", {
            values: ["private-value", "private-value-long", "short"],
        }),
        "a [REDACTED] b [REDACTED]",
    );
    // A value shorter than eight characters would blank ordinary words.
    assertEquals(redactText("short", { values: ["short"] }), "short");
});

Deno.test("structured evidence can keep SHA-256 identities", () => {
    const sha = "e".repeat(64);
    assertEquals(redactText(sha, { credentialHex: false }), sha);
    assertEquals(redactText(sha), "[REDACTED]");
    assertEquals(redactValue({ a: [sha, 1] }), { a: ["[REDACTED]", 1] });
});

Deno.test("a tail keeps whole lines within its bound and drops a cut first line", () => {
    const tail = publicTail("x".repeat(100) + "\nsecond\nthird\n", 16);
    assertEquals(tail, { output: "second\nthird\n", truncated: true });
    assertEquals(publicTail("short\n", 16), {
        output: "short\n",
        truncated: false,
    });
    // Discarded older bytes drop the first line even within the bound.
    assertEquals(publicTail("partial\nkept\n", 64, { discarded: true }), {
        output: "kept\n",
        truncated: true,
    });
});

Deno.test("a line longer than the bound is named and the lines before it are kept", () => {
    // Check 21615: a summary line over 16 KiB left only the last two lines of the output.
    const long = "  passed       fixtures (budget skipped: " + "unit, ".repeat(4000) + ")";
    const raw = "Task check summary\n  FAILED       pest (40.0s)\n" + long +
        "\nNot in this check: CI runs them.\nTask check FAILED in 206.6s\n";
    const { output } = publicTail(raw, 16384);
    assertEquals(
        output,
        "Task check summary\n  FAILED       pest (40.0s)\n" +
            `[a line of ${encoder.encode(long).length} bytes omitted]\n` +
            "Not in this check: CI runs them.\nTask check FAILED in 206.6s\n",
    );
    // A marker that no longer fits ends the tail.
    assertEquals(publicTail("x".repeat(100) + "\nlast\n", 12).output, "last\n");
});

Deno.test("a known value split at the tail boundary never appears even partly", () => {
    const secret = "straddle-secret-0123456789abcdef";
    for (let offset = 0; offset < secret.length + 12; offset++) {
        const raw = secret + "0".repeat(4096 - offset) + "\n" + secret + "\n";
        const { output } = publicTail(raw, 4096, { values: [secret] });
        assertEquals(encoder.encode(output).length <= 4096, true);
        for (let start = 0; start + 8 <= secret.length; start++) {
            assertEquals(
                output.includes(secret.slice(start, start + 8)),
                false,
            );
        }
    }
});

Deno.test("lines holding a fragment of a known value are dropped, not replaced", () => {
    const secret = "unique-private-fragment-0123456789";
    const raw = ("x" + secret.slice(3, 11) + "\n").repeat(512) + "last\n";
    const { output } = publicTail(raw, 4096, { values: [secret] });
    assertEquals(output, "last\n");
});

Deno.test("invalid UTF-8 never joins pieces into a known value", () => {
    const secret = "unique-private-fragment-0123456789";
    const pieces: number[] = [];
    for (let n = 0; n < secret.length; n += 7) {
        if (n) pieces.push(0xff);
        pieces.push(...encoder.encode(secret.slice(n, n + 7)));
    }
    const { output } = publicTail(new Uint8Array(pieces), 4096, {
        values: [secret],
    });
    assertEquals(output.includes(secret), false);
});

Deno.test("a downloaded file is read from its end, redacted and deleted", async () => {
    const directory = await Deno.makeTempDir();
    const path = `${directory}/output`;
    await Deno.writeTextFile(
        path,
        "0".repeat(1048576) + "\nTOKEN=abc\nvisible\n",
    );
    assertEquals(await readPublicTail(path, 4096), {
        output: "TOKEN=[REDACTED]\nvisible\n",
        truncated: true,
    });
    assertEquals([...Deno.readDirSync(directory)], []);
    assertEquals(await readPublicTail(path, 4096), null);
});

Deno.test("the capture wrapper keeps the command literal and its exit code", async () => {
    const directory = await Deno.makeTempDir();
    const argv = capturedArgv(directory + "/out", "step", [
        "sh",
        "-c",
        'printf "%s\\n" "$1"; echo err >&2; exit 7',
        "_",
        "$(touch never) 'quoted'",
    ]);
    const result = await new Deno.Command(argv[0], {
        args: argv.slice(1),
        cwd: directory,
        stdout: "piped",
        stderr: "piped",
    }).output();
    assertEquals(result.code, 7);
    assertEquals(result.stdout.length + result.stderr.length, 0);
    assertEquals(
        await Deno.readTextFile(directory + "/out/step"),
        "$(touch never) 'quoted'\nerr\n",
    );
    assertEquals((await Deno.stat(directory + "/out")).mode! & 0o777, 0o700);
    assertEquals(
        [...Deno.readDirSync(directory)].map((entry) => entry.name),
        ["out"],
    );
});

Deno.test("a GitHub installation token in the new format, with dots and dashes, is redacted whole", () => {
    // The shape of the token that Composer echoed in `Your github oauth token for github.com contains invalid characters`.
    const token = "ghs_" + "A".repeat(20) + "_" + ["eyJhbGciOiJSUzI1NiJ9", "eyJpYXQiOjE3NjIzMzQ2NjV9", "sig-nature_ok"].join(".");
    const text = `In BaseIO.php line 143:\n  Your github oauth token for github.com contains invalid characters: "${token}"\n`;

    assertEquals(
        redactText(text),
        'In BaseIO.php line 143:\n  Your github oauth token for github.com contains invalid characters: "[REDACTED]"\n',
    );
    assertEquals(publicTail(text, 4096).output.includes("eyJ"), false);
});

Deno.test("a token that a console error box wrapped over padded lines is redacted whole", () => {
    // Composer's error block, as the setup output kept it: the token breaks at the box width, each line padded on both sides.
    const text = [
        "In BaseIO.php line 143:",
        "                                                                               ",
        '  Your github oauth token for github.com contains invalid characters: "ghs_ABCDEFGHIJKLMNOPQRSTUVWX_eyJhbGciOiJSUzI1NiJ9.eyJpYXQiOjE3NjIzMzQ2NjV9.sig-na  ',
        '  ture_ok"                                                                     ',
        "",
    ].join("\n");
    const output = redactText(text);

    assertEquals(output.includes("eyJ"), false);
    assertEquals(output.includes("ture_ok"), false);
    assertEquals(output.includes("In BaseIO.php line 143:"), true);
});

Deno.test("plain output after a token stays, and every GitHub token kind is redacted", () => {
    const text = [
        "token ghp_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345",
        "Done",
        "vendor",
        "ghu_ABCDEFGHIJKLMNOPQRSTUVWXYZ012345 github_pat_11ABCDEFG0abcdefghijklmnopqrstuvwxyz_0123456789",
        "next line here",
    ].join("\n");
    const output = redactText(text);

    assertEquals(output.includes("ABCDEFGH"), false);
    assertEquals(output.includes("github_pat_"), false);
    assertEquals(output.split("\n").slice(1, 3), ["Done", "vendor"]);
    assertEquals(output.endsWith("next line here"), true);
});

Deno.test("adversarial 256 KiB text is redacted in linear time", () => {
    const size = 262144;
    const inputs = [
        "x-".repeat(size / 2),
        "a.b+c".repeat(size / 5) + "://",
        "token=a ".repeat(size / 8),
        '{"password":"'.repeat(size / 13),
        '"a":'.repeat(size / 4),
        "password=[".repeat(size / 10),
        "Cookie: ".repeat(size / 8),
    ];
    for (const input of inputs) {
        const started = performance.now();
        redactText(input);
        const elapsed = performance.now() - started;
        assertEquals(
            elapsed < 250,
            true,
            `${input.slice(0, 16)}… took ${elapsed} ms`,
        );
    }
});

Deno.test("repeated field names keep each value's quoting, header and metric rules", () => {
    assertEquals(
        redactText([
            'token=first token="two words" token={"nested":"private"}',
            '"Cookie": "first"\nCookie: second and third',
            'token_count=12 token_count=private token_count=null',
            'public_key=visible public_key="still visible" key=prose',
        ].join("\n")),
        [
            'token=[REDACTED] token=[REDACTED] token=[REDACTED]',
            '"Cookie": [REDACTED]\nCookie: [REDACTED]',
            'token_count=12 token_count=[REDACTED] token_count=null',
            'public_key=visible public_key="still visible" key=prose',
        ].join("\n"),
    );
});

Deno.test("session identifiers are secret fields in text", () => {
    assertEquals(
        redactText(
            'session=abc123def sessionid: s-42 PHPSESSID=f00ba5 session_id=x9\n{"sessionId": "q1"}',
        ),
        'session=[REDACTED] sessionid: [REDACTED] PHPSESSID=[REDACTED] session_id=[REDACTED]\n{"sessionId": [REDACTED]}',
    );
    assertEquals(
        redactText("The session ended after an hour."),
        "The session ended after an hour.",
    );
});

Deno.test("a 64-hex credential printed in colour is redacted, and plain output stays", () => {
    const hex = "a1".repeat(32);
    assertEquals(
        redactText("key: \x1b[31m" + hex + "\x1b[0m done"),
        "key: [REDACTED] done",
    );
    assertEquals(redactText("plain output, no secrets\n"), "plain output, no secrets\n");
});

Deno.test("a 64-hex credential joined to the next word by a stripped colour code is redacted", () => {
    const hex = "a1".repeat(32);
    assertEquals(redactText(hex + "\x1b[0mfoo"), "[REDACTED]foo");
});

Deno.test("two 64-hex credentials joined by a stripped colour code are both redacted", () => {
    const first = "a1".repeat(32);
    const second = "b2".repeat(32);
    assertEquals(
        redactText(first + "\x1b[0m" + second),
        "[REDACTED][REDACTED]",
    );
});

Deno.test("a 64-hex credential after the tput sgr0 charset reset is redacted", () => {
    const hex = "c3".repeat(32);
    assertEquals(redactText("key \x1b(B\x1b[m" + hex + " end"), "key [REDACTED] end");
    assertEquals(redactText("\x1b)0\x1b7" + hex + "\x1b8"), "[REDACTED]");
    assertEquals(redactText("x\x1b]0;title\x07" + hex), "x]0;title\x07[REDACTED]");
});

Deno.test("a GitHub token after a colour code that follows a word is redacted", () => {
    const token = "ghp_" + "A".repeat(36);
    assertEquals(redactText("got\x1b[32m" + token + "\x1b[0m"), "got[REDACTED]");
});

Deno.test("plain output without escapes passes through byte for byte, CRLF included", () => {
    const plain = "line one\r\nline two: done\r\n\r\nsha 1234\n";
    assertEquals(redactText(plain), plain);
});

Deno.test("a GitHub token wrapped in a coloured console error box is redacted on every line", () => {
    const lines = ["", "ghs_AAAAAAAAAAAAAAAAAAAA_eyJhbGciOi.sig-na", "ture_ok", ""];
    const box = (open: string, close: string) =>
        lines.map((s) => open + "  " + s.padEnd(40) + "  " + close + "\n").join("");
    const out = redactText(box("\x1b[37;41m", "\x1b[39;49m"));
    assertEquals(out.includes("ture_ok"), false, out);
    assertEquals(out.includes("ghs_"), false, out);
    // The same box without colour redacts the same way.
    assertEquals(out, redactText(box("", "")));
    assertEquals(redactText(box("", "").replaceAll("\n", "\r\n")).includes("ture_ok"), false);
});

Deno.test("a GitHub token or JWT cut by a colour code inside it is redacted in full", () => {
    const token = "ghp_" + "A".repeat(16) + "\x1b[1m" + "A".repeat(20) + "\x1b[0m";
    assertEquals(redactText("got " + token + " end"), "got [REDACTED] end");
    const jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.SflKxw\x1b[01;31mRJSMeKKF2QT4fwpM\x1b[m";
    assertEquals(redactText("token " + jwt + " end"), "token [REDACTED] end");
    assertEquals(redactText("ey\x1b[1mJabcdefghij.eyJabcdefghij.sig"), "[REDACTED]");
});
