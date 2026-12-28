// selectstart can target the text node itself. Key events normally target the focused element.
function elementAt(node: Node | null): HTMLElement | null {
  return node?.nodeType === 1 ? (node as HTMLElement) : (node?.parentElement ?? null);
}

function isEditor(el: HTMLElement | null) {
  return el?.tagName === 'INPUT' || el?.tagName === 'TEXTAREA' || el?.isContentEditable;
}

/** Follow the actual CSS, including module-scoped facts, status text and nested controls. */
function selectionBlock(view: Window, start: HTMLElement | null) {
  let block: HTMLElement | null = null;
  for (let el = start; el; el = el.parentElement) {
    const style = view.getComputedStyle(el);
    const policy = style.userSelect || style.webkitUserSelect;
    if (policy === 'none') break;
    if (policy === 'text' || policy === 'all') {
      block = el;
      // A command, path or labelled value can sit in a wider selectable fact.
      // Stop here so Select All leaves the adjacent Copy feedback out.
      if (el.matches('code, pre, .mono, .inline-code, .selectable')) break;
    }
  }
  return block;
}

/** Cover portals as well as the shell. A web view's Select All can span unrelated panels. */
export function bindSelectionGuards(doc: Document) {
  const view = doc.defaultView!;
  const onSelectStart = (event: Event) => {
    const el = elementAt(event.target as Node | null);
    if (!isEditor(el) && !selectionBlock(view, el)) event.preventDefault();
  };
  const onKey = (event: KeyboardEvent) => {
    if (
      event.defaultPrevented ||
      event.isComposing ||
      event.altKey ||
      event.shiftKey ||
      !(event.metaKey || event.ctrlKey) ||
      event.key.toLowerCase() !== 'a'
    )
      return;
    const focus = elementAt(event.target as Node | null);
    if (isEditor(focus)) return;
    event.preventDefault();
    // Dragging over a command or an error needn't move focus off the body.
    const selection = doc.getSelection();
    const anchor = selection?.anchorNode;
    const start = anchor && focus?.contains(anchor) ? elementAt(anchor) : focus;
    const block = selectionBlock(view, start);
    if (block) selection?.selectAllChildren(block);
  };
  doc.addEventListener('selectstart', onSelectStart);
  doc.addEventListener('keydown', onKey);
  return () => {
    doc.removeEventListener('selectstart', onSelectStart);
    doc.removeEventListener('keydown', onKey);
  };
}
