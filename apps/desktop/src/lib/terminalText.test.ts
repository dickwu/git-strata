import { describe, expect, test } from 'bun:test';
import { terminalText } from './terminalText';

const ESC = '\u001b';
const BEL = '\u0007';
/** What `@clack/prompts` writes between two frames of a spinner. */
const again = `${ESC}[1G${ESC}[J`;

describe('the final state of terminal output', () => {
  test('the spinner of "npx skills update" leaves its last line, not every frame', () => {
    // As captured from a pipe: a hidden cursor, a wrapped message, and the frames in one line.
    const long =
      'Parsing a source with a message that is much longer than eighty columns, so \nthat the spinner has to wrap it over two lines';
    const raw = [
      'Checking for skill updates...\n',
      `${ESC}[?25l│\n`,
      '◒  Cloning repository',
      `${again}◐  Cloning repository`,
      `${again}◓  Cloning repository.`,
      `${again}◑  ${long}`,
      `${ESC}[1A${again}◒  ${long}.`,
      `${ESC}[1A${again}◇  Found 1 skill\n`,
      `${ESC}[?25h${ESC}[32m✓${ESC}[39m Updated git-strata\n`,
    ].join('');
    expect(terminalText(raw)).toBe(
      ['Checking for skill updates...', '│', '◇  Found 1 skill', '✓ Updated git-strata'].join('\n')
    );
  });

  test('a carriage return writes over the line and keeps what is longer', () => {
    expect(terminalText('10%\r50%\r100%')).toBe('100%');
    expect(terminalText('downloading\rdone')).toBe('doneloading');
    expect(terminalText(`downloading\r${ESC}[Kdone`)).toBe('done');
    expect(terminalText('one\r\ntwo\r\n')).toBe('one\ntwo');
  });

  test('erasing takes the part of the line or of the text that it names', () => {
    expect(terminalText(`abcdef${ESC}[4G${ESC}[K`)).toBe('abc');
    expect(terminalText(`abcdef${ESC}[4G${ESC}[1K`)).toBe('    ef');
    expect(terminalText(`abcdef${ESC}[2K${ESC}[Gnew`)).toBe('new');
    expect(terminalText(`a\nb\nc${ESC}[2A${ESC}[J`)).toBe('a');
    expect(terminalText(`a\nb\nc${ESC}[1J`)).toBe('');
    expect(terminalText(`old\ntext${ESC}[H${ESC}[2Jnew`)).toBe('new');
  });

  test('lines above the cursor are drawn again in place', () => {
    const list = (a: string, b: string) => `${a}${ESC}[K\n${b}${ESC}[K\n`;
    const raw = `${list('- one', '- two')}${ESC}[2A${list('+ one', '- two')}${ESC}[2F${list('+ one', '+ two')}end`;
    expect(terminalText(raw)).toBe('+ one\n+ two\nend');
    // "eraseLines" of Ink: up, line by line, then the text again.
    expect(terminalText(`a\nb${ESC}[2K${ESC}[1A${ESC}[2K${ESC}[Gc`)).toBe('c');
    expect(terminalText(`a\nb\nc${ESC}[2A${ESC}[1B${ESC}[Gx`)).toBe('a\nx\nc');
    expect(terminalText(`a\nb${ESC}[A${ESC}[Ez`)).toBe('a\nz');
  });

  test('colors, titles, links and modes are dropped, their text stays', () => {
    expect(terminalText(`${ESC}[1;38;5;102mbold${ESC}[0m plain`)).toBe('bold plain');
    expect(terminalText(`${ESC}]0;a title${BEL}text`)).toBe('text');
    const link = `${ESC}]8;;https://example.test${ESC}\\here${ESC}]8;;${ESC}\\`;
    expect(terminalText(`see ${link}.`)).toBe('see here.');
    expect(terminalText(`${ESC}(B${ESC}7${ESC}=${ESC}[?2004htext${ESC}[?1l${ESC}>${ESC}8`)).toBe(
      'text'
    );
    expect(terminalText(`${ESC}P1$r0m${ESC}\\${ESC}_app${ESC}\\text`)).toBe('text');
    // The one-character forms of the same introducers.
    expect(terminalText('\u009b31mred\u009b0m \u009d0;title\u009ctext')).toBe('red text');
  });

  test('a sequence that is cut off or unknown leaves nothing behind', () => {
    expect(terminalText(`text${ESC}`)).toBe('text');
    expect(terminalText(`text${ESC}[`)).toBe('text');
    expect(terminalText(`text${ESC}[12;`)).toBe('text');
    expect(terminalText(`text${ESC}[5n${ESC}[3q`)).toBe('text');
    // Without its end a title runs to the end of its line, not over all that follows.
    expect(terminalText(`${ESC}]0;title\ntext`)).toBe('text');
  });

  test('bells and other controls are not text, backspace and tab move', () => {
    expect(terminalText(`a${BEL}b\u0000c\u007f`)).toBe('abc');
    expect(terminalText('|\b/\b-\bdone')).toBe('done');
    expect(terminalText('a\tb\n\tc')).toBe('a       b\n        c');
    expect(terminalText('\b\bx')).toBe('x');
  });

  test('a cursor sent far away does not make the text huge', () => {
    const far = `a${ESC}[999999999C|\n${ESC}[999999999Gb${ESC}[999999999B${ESC}[999999999Ac`;
    expect(terminalText(far).length).toBeLessThan(3000);
    expect(terminalText(`a\nb${ESC}[99Bc`)).toBe('a\nbc');
  });

  test('writing over half of a wide sign blanks the rest of it', () => {
    expect(terminalText('🎉 done\rx')).toBe('x  done');
    expect(terminalText('🎉 done')).toBe('🎉 done');
  });

  test('plain text stays as it is, without blank lines around it', () => {
    const plain = 'Checking for updates\n\n  npx skills add a@b\n    → https://example.test';
    expect(terminalText(plain)).toBe(plain);
    expect(terminalText(`\n\n${plain}  \n\n`)).toBe(plain);
    expect(terminalText('')).toBe('');
    expect(terminalText(`${ESC}[?25l${ESC}[?25h`)).toBe('');
  });
});
