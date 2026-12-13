// Undo / redo for what the page can take back: clearing the session and removing
// files from it. The desktop undoes overwrite batches; the mirror never overwrites anything, so
// these are the destructive steps it has. Each entry is `{ label, undo(), redo() }`.

const LIMIT = 64;

export class History {
  constructor(limit = LIMIT) {
    this.limit = limit;
    this.done = [];
    this.undone = [];
  }

  /** Record a step that already happened; a new step forgets what was undone. */
  push(step) {
    this.done.push(step);
    if (this.done.length > this.limit) this.done.shift();
    this.undone = [];
  }

  get canUndo() {
    return this.done.length > 0;
  }

  get canRedo() {
    return this.undone.length > 0;
  }

  /** Take the last step back; returns it, or null when there is none. */
  undo() {
    const step = this.done.pop();
    if (!step) return null;
    step.undo();
    this.undone.push(step);
    return step;
  }

  /** Do the last undone step again; returns it, or null. */
  redo() {
    const step = this.undone.pop();
    if (!step) return null;
    step.redo();
    this.done.push(step);
    return step;
  }

  clear() {
    this.done = [];
    this.undone = [];
  }
}
