import { expect, it } from "vitest";
import {
  mentionTokenAt,
  replaceMentionToken,
} from "@/features/sessions/mentionToken";

const tokenFixtures = [
  {
    text: "@",
    cursor: 1,
    token: { start: 0, end: 1, query: "" },
    replacement: "@docs/read-me.md ",
  },
  {
    text: "@Comp",
    cursor: 5,
    token: { start: 0, end: 5, query: "Comp" },
    replacement: "@docs/read-me.md ",
  },
  {
    text: "look at @src/App",
    cursor: 16,
    token: { start: 8, end: 16, query: "src/App" },
    replacement: "look at @docs/read-me.md ",
  },
  {
    text: "x @partial y",
    cursor: 6,
    token: { start: 2, end: 10, query: "par" },
    replacement: "x @docs/read-me.md y",
  },
  {
    text: "nick@example.com",
    cursor: 8,
    token: null,
    replacement: null,
  },
  {
    text: "a@b",
    cursor: 3,
    token: null,
    replacement: null,
  },
  {
    text: "@App.tsx now",
    cursor: 12,
    token: null,
    replacement: null,
  },
  {
    text: "> @quoted",
    cursor: 9,
    token: null,
    replacement: null,
  },
  {
    text: "   > @quoted",
    cursor: 12,
    token: null,
    replacement: null,
  },
  {
    text: "@@double",
    cursor: 8,
    token: null,
    replacement: null,
  },
];

it.each(tokenFixtures)(
  "matches desktop token behavior: $text at $cursor",
  ({ text, cursor, token: expected, replacement }) => {
    const token = mentionTokenAt(text, cursor);
    expect(token).toEqual(expected);
    if (token)
      expect(replaceMentionToken(text, token, "docs/read-me.md")).toBe(
        replacement,
      );
  },
);
it("limits queries and does not change text outside the active mention", () => {
  expect(mentionTokenAt("@" + "a".repeat(121), 122)).toBeNull();
  const text = "@one and @partial after";
  expect(
    replaceMentionToken(text, mentionTokenAt(text, 14)!, "folder/file.ts"),
  ).toBe("@one and @folder/file.ts after");
});
