import { expect } from 'expect';
import { Pool } from 'postgrejs';

/**
 * Pool hands its configuration to lightning-pool one field at a time, and
 * PoolConfiguration extends lightning-pool's own type, so an option missing
 * from that copy compiles and is ignored. These pin the copy rather than
 * what each option does, which is lightning-pool's to test.
 */
describe('Pool options', () => {
  // Every option lightning-pool takes, each set to something other than
  // its default. A pool that is never started opens no connection, so
  // `min` and `minIdle` above zero cost nothing here.
  const OPTIONS = {
    acquireMaxRetries: 3,
    acquireRetryWait: 250,
    acquireTimeoutMillis: 5000,
    fifo: false,
    houseKeepInterval: 250,
    idleTimeoutMillis: 5000,
    max: 7,
    maxQueue: 50,
    maxUses: 3,
    min: 1,
    minIdle: 1,
    validation: true,
  };

  function lightningOptions(pool: Pool): Record<string, unknown> {
    return (pool as unknown as { _pool: { options: Record<string, unknown> } })
      ._pool.options;
  }

  it('should pass every option on to the pool underneath', async () => {
    const pool = new Pool({ ...OPTIONS });
    try {
      const options = lightningOptions(pool);
      for (const [key, value] of Object.entries(OPTIONS))
        expect([key, options[key]]).toStrictEqual([key, value]);
    } finally {
      await pool.close(0);
    }
  });

  it('should cover every option lightning-pool has', async () => {
    // Read from lightning-pool itself, so an option it adds later fails
    // here until Pool passes it on and OPTIONS lists it.
    const pool = new Pool();
    try {
      const proto = Object.getPrototypeOf(lightningOptions(pool));
      const names = Object.entries(Object.getOwnPropertyDescriptors(proto))
        .filter(([, d]) => d.get && d.set)
        .map(([name]) => name)
        .sort();
      expect(names).toStrictEqual(Object.keys(OPTIONS).sort());
    } finally {
      await pool.close(0);
    }
  });
});
