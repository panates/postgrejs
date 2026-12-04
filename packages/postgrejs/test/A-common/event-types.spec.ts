import { expect } from 'expect';
import {
  Connection,
  type ConnectionLostError,
  type DatabaseError,
  Pool,
} from 'postgrejs';

/*
 * Connection and Pool declare their events as typed maps. Listener shapes
 * that compiled before the maps existed must still compile; the type-check
 * of this file is most of the test.
 */
describe('Typed events', () => {
  it('should accept the listener shapes callers already write', () => {
    const connection = new Connection();
    connection.on('close', (...args: any[]) => args);
    connection.on('close', (reason?: ConnectionLostError) => reason);
    connection.on('close', () => undefined);
    connection.on('error', (err: Error) => err);
    connection.on('notice', (msg: any) => msg);
    connection.on('notice', (msg: DatabaseError) => msg.message);
    connection.on('query', (sql: string) => sql);
    connection.on('debug', event => event.location);
    connection.once('ready', () => undefined);
    connection.on('some-custom-event', (a: number, b: string) => [a, b]);
    connection.off('close', () => undefined);

    const pool = new Pool();
    pool.on('error', (err: Error) => err);
    pool.on('error', (err, info) => [err.message, info?.tries]);
    pool.on('acquire', resource => resource.processID);
    pool.on('notice', (msg, conn) => [msg.message, conn.processID]);
    expect(connection.listenerCount('close')).toStrictEqual(3);
    expect(pool.listenerCount('error')).toStrictEqual(2);
  });

  it('should type the arguments of a declared event', () => {
    const connection = new Connection();
    // @ts-expect-error - close's reason is undefined after close(), so a
    // listener has to accept that; before the maps this compiled.
    connection.on('close', (reason: ConnectionLostError) => reason);
    // @ts-expect-error - a notice is a DatabaseError, not a number
    connection.on('notice', (msg: number) => msg);
    connection.on('query', (sql, options) => [sql.length, options?.params]);
    let received: unknown;
    connection.on('notice', msg => (received = msg.severity));
    connection.emit('notice', { severity: 'NOTICE' } as DatabaseError);
    expect(received).toStrictEqual('NOTICE');
  });
});
