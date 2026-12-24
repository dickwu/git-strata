const ESC = '\u001b';
const TAB = 8;
/** How far right a jump goes. Text that is simply longer keeps its length. */
const RIGHT_EDGE = 999;

/**
 * What a terminal shows once `raw` is all out. A program that draws a spinner goes back and
 * writes over its last frame, so the raw output holds every frame of it. Colors, titles and
 * links are dropped. A pipe has no width and no height, so nothing wraps and nothing scrolls
 * out: the text is all there, however long.
 */
export function terminalText(raw: string): string {
  const lines = [''];
  let row = 0;
  let col = 0;

  const moveTo = (toRow: number, toCol: number) => {
    row = Math.min(Math.max(0, toRow), lines.length - 1);
    col = Math.min(Math.max(0, toCol), Math.max(col, RIGHT_EDGE));
  };

  const newLine = () => {
    if (row === lines.length - 1) lines.push('');
    moveTo(row + 1, 0);
  };

  const put = (text: string) => {
    const line = lines[row];
    lines[row] = line.slice(0, col).padEnd(col) + text + line.slice(col + text.length);
    col += text.length;
  };

  const write = (text: string) => {
    for (const piece of text.split(/(\p{Cc})/u)) {
      if (piece === '\n') newLine();
      else if (piece === '\r') col = 0;
      else if (piece === '\b') col = Math.max(0, col - 1);
      else if (piece === '\t') col += TAB - (col % TAB);
      else if (!/^\p{Cc}/u.test(piece)) put(piece);
    }
  };

  /** `mode` as the sequences have it: 0 after the cursor, 1 up to it, 2 all. */
  const eraseLine = (mode: number) => {
    const line = lines[row];
    if (mode === 0) lines[row] = line.slice(0, col);
    else if (mode === 1) lines[row] = ' '.repeat(col + 1) + line.slice(col + 1);
    else lines[row] = '';
  };

  const erase = (mode: number) => {
    eraseLine(mode);
    if (mode === 0) lines.splice(row + 1);
    else if (mode === 1) lines.fill('', 0, row);
    else lines.fill('');
  };

  const control = (name: string | undefined, args: string) => {
    const [first, second = 0] = args.split(';').map((arg) => Number.parseInt(arg, 10) || 0);
    const n = Math.max(1, first);
    switch (name) {
      case 'A':
        return moveTo(row - n, col);
      case 'B':
        return moveTo(row + n, col);
      case 'C':
        return moveTo(row, col + n);
      case 'D':
        return moveTo(row, col - n);
      case 'E':
        return moveTo(row + n, 0);
      case 'F':
        return moveTo(row - n, 0);
      case 'G':
        return moveTo(row, n - 1);
      case 'H':
      case 'f':
        return moveTo(n - 1, second - 1);
      case 'J':
        return erase(first);
      case 'K':
        return eraseLine(first);
    }
  };

  // Each control character of U+0080 to U+009F stands for ESC and one character.
  const [start, ...sequences] = raw
    .replace(/[\u0080-\u009f]/g, (c) => ESC + String.fromCharCode(c.charCodeAt(0) - 0x40))
    .split(ESC);
  write(start);
  for (const text of sequences) {
    const csi = /^\[([0-?]*)[ -/]*([@-~])?/.exec(text);
    if (csi) {
      const [matched, args, name] = csi;
      control(name, args);
      write(text.slice(matched.length));
    } else if (/^[\]PX^_]/.test(text)) {
      // A title, a link or the like: up to the bell or the ESC that ends it, or to the line's end.
      const end = text.search(/\p{Cc}/u);
      if (end >= 0) write(text.slice(end));
    } else {
      write(text.replace(/^[ -/]*[0-~]?/, ''));
    }
  }

  return lines
    .map((line) => line.replace(/\p{Cs}/gu, ' ').trimEnd())
    .join('\n')
    .replace(/^\n+|\n+$/g, '');
}
