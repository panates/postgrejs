import type { DataFormat } from '../constants.js';

/** How a `Connection.callFunction()` sends its arguments and reads back its result. */
export interface FunctionCallOptions {
  /**
   * Format of each argument, applied positionally - omit for text (the
   * default) applied to every argument, a single entry to apply it to all
   * of them, or one entry per argument.
   *
   * @defaultValue text for every argument
   */
  argFormats?: DataFormat[];
  /**
   * Format the function's return value comes back in.
   *
   * @defaultValue DataFormat.text
   */
  resultFormat?: DataFormat;
  /**
   * Aborts the call when the signal fires: the call is cancelled on the
   * server and the promise rejects with the signal's own reason, with the
   * database error attached as `cause`.
   *
   * Cancelling is a request rather than a guarantee - it travels on its own
   * connection and the function may finish first - so the call settles when
   * the server has actually finished with it, not the moment abort() is
   * called.
   */
  signal?: AbortSignal;
}
