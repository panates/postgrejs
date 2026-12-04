import type { DatabaseError } from '../protocol/database-error.js';

/**
 * The events a `PreparedStatement` emits, with the arguments each
 * listener receives.
 */
export interface PreparedStatementEvents {
  /**
   * The statement was closed on the server, after every outstanding
   * reference (see `close()`) was released.
   */
  close: [];
  /**
   * The server sent a notice while this statement's own Close/Sync
   * messages were in flight; the connection emits it too. Notices raised
   * by `execute()` arrive on the connection only.
   */
  notice: [msg: DatabaseError];
}
