/**
 * Puts a message for the terminal together. Its own tabs and line breaks stay. In a value, each character that
 * a terminal obeys instead of printing appears by its number, such as `U+001B`: a name, an address or an error
 * can be somebody else's, and could otherwise change the screen or look like a line of `ngpu`.
 */
export function plain(text: TemplateStringsArray, ...values: unknown[]): string {
  const shown = values.map((value) =>
    String(value).replace(
      /[\p{Cc}\p{Bidi_Control}\u2028\u2029]/gu,
      (char) => `U+${char.codePointAt(0)!.toString(16).toUpperCase().padStart(4, "0")}`,
    ),
  );
  return String.raw({ raw: text }, ...shown);
}
