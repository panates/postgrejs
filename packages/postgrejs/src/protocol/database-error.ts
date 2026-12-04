import type { BatchCommandResult } from '../interfaces/batch-result.js';
import { Protocol } from './protocol.js';

/**
 * An error the server reported, with every field it sent.
 *
 * Built by the client from the server's `ErrorResponse`, never by you; it
 * is what `query()`, `execute()` and the other methods that run a
 * statement throw or reject with when the server refuses it.
 *
 * `code` is the five-character SQLSTATE and is the thing to branch on -
 * `23505` for a unique violation, `40P01` for a deadlock - since the
 * message is localized and may be reworded between releases. Every other
 * field is optional, because the server sends only the ones that apply
 * to the error; an absent one is undefined.
 */
export class DatabaseError extends Error {
  /**
   * Which entry of a multi-statement submission the server rejected -
   * PreparedStatement.executeBatch()'s parameter sets, or the statements
   * given to Connection.pipeline(). Entries after this index never ran:
   * PostgreSQL discards everything between an error and the single Sync
   * that closes such a submission.
   */
  failedIndex?: number;
  /**
   * The parameter sets that completed before the failure, in order. Set
   * only by `PreparedStatement.executeBatch()`, not by `pipeline()`. Unless
   * a transaction was already open, they were rolled back with the batch.
   */
  /* The batch shares one implicit transaction. pipeline() keeps no results
     of the statements before the failed one. */
  batchResults?: BatchCommandResult[];
  /**
   * The message exactly as PostgreSQL sent it. `message` may have the
   * position, the source line and a caret added; match patterns against
   * this one. Equal to `message` when nothing was added.
   */
  /* PostgreSQL does not always put the interesting part in a field, so an
     anchored pattern like /^column (.+) does not exist$/ is how a column
     name is read, and the decoration would defeat it. */
  readonly serverMessage: string;
  /**
   * How serious the error is: `ERROR`, `FATAL` or `PANIC`, or for a
   * notice `WARNING`, `NOTICE`, `DEBUG`, `INFO` or `LOG`.
   */
  severity?: string;
  /** The SQLSTATE error code, five characters, such as `23505`. */
  code?: string;
  /** A secondary message with more detail about the problem. */
  detail?: string;
  /** A suggestion of what to do about the problem. */
  hint?: string;
  /**
   * Where in the query text the error occurred, as a 1-based character
   * index into the original query string.
   */
  position?: number;
  /**
   * Like `position`, but an index into `internalQuery`, a query the
   * server generated internally. Kept as the string the server sent.
   */
  internalPosition?: string;
  /** The text of the internally generated query that failed, such as a statement inside a PL/pgSQL function. */
  internalQuery?: string;
  /** The context in which the error occurred, such as a call stack of PL/pgSQL functions. */
  where?: string;
  /** The name of the schema the error is associated with. */
  schema?: string;
  /** The name of the table the error is associated with. */
  table?: string;
  /** The name of the column the error is associated with. */
  column?: string;
  /** The name of the data type the error is associated with. */
  dataType?: string;
  /** The name of the constraint the error is associated with. */
  constraint?: string;
  /**
   * The 1-based line number of `position` within the SQL text.
   *
   * Not sent by the server: `Connection` computes it from `position`, and
   * only when `position` is present. With it, `message` gets an
   * `at line N column M` suffix and the offending line.
   */
  lineNr?: number;
  /** The column of `position` within its line. Computed like `lineNr`. */
  colNr?: number;
  /** The text of the line `position` falls on. Computed like `lineNr`. */
  line?: string;

  constructor(msg: Protocol.ErrorResponseMessage) {
    super(msg.message);
    Object.assign(this, {
      ...msg,
      line: undefined,
      file: undefined,
      routine: undefined,
    });
    if (msg.position) this.position = parseInt(msg.position, 10) || undefined;
    // Read off `message` rather than off `msg`, and after the assign
    // above, so the two cannot drift apart - whatever this error was
    // built to say, before anything decorates it.
    this.serverMessage = this.message;
  }
}
