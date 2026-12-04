import type { DataFormat } from '../constants.js';

/** How a `Connection.callFunction()` sends its arguments and reads back its result. */
export interface FunctionCallOptions {
  /**
   * Format of each argument: one entry for all of them, or one per
   * argument.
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
   * Cancels the call on the server when the signal fires; the call then
   * rejects with the signal's reason.
   */
  /* The database error is attached as `cause`. Cancelling is a request
     rather than a guarantee: it travels on its own connection and the
     function may finish first, so the call settles when the server has
     finished with it, not the moment abort() is called. */
  signal?: AbortSignal;
}
