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
}
