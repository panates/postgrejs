/** The events a `Cursor` emits, with the arguments each listener receives. */
export interface CursorEvents {
  /** A batch of rows arrived from the server. */
  fetch: [rows: any[]];
  /** The cursor has closed. Fires once. */
  close: [];
}
