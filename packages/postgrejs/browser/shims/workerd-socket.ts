/* src/protocol/workerd-socket.ts in the browser build. PgSocket constructs
   a WorkerdSocket only on Cloudflare Workers, which never loads this build,
   and otherwise only asks `instanceof WorkerdSocket`, which this class
   answers false for every socket it is given. */

export class WorkerdSocket {
  readonly secure = false;

  constructor() {
    throw new Error('The browser build has no Cloudflare Workers socket');
  }
}
