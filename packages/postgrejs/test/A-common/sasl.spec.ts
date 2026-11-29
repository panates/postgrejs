import { expect } from 'expect';
import { SASL } from '../../src/protocol/sasl.js';

describe('SASL (SCRAM-SHA-256)', () => {
  describe('createSession()', () => {
    it('should announce channel binding in use when bindingData is given', () => {
      const session = SASL.createSession(
        'alice',
        'SCRAM-SHA-256-PLUS',
        Buffer.from('cert-hash'),
        true,
      );
      expect(session.gs2Header).toStrictEqual('p=tls-server-end-point,,');
      expect(
        session.clientFirstMessage.startsWith(session.gs2Header),
      ).toStrictEqual(true);
    });

    it('should announce "supported but unused" when the client could bind but has no data for it', () => {
      const session = SASL.createSession(
        'alice',
        'SCRAM-SHA-256',
        undefined,
        true,
      );
      expect(session.gs2Header).toStrictEqual('y,,');
    });

    it('should announce plain "not supported" otherwise', () => {
      const session = SASL.createSession('alice', 'SCRAM-SHA-256');
      expect(session.gs2Header).toStrictEqual('n,,');
    });

    it('should write the client-first-message as n=<username>,r=<nonce>, prefixed by the header', () => {
      const session = SASL.createSession('alice', 'SCRAM-SHA-256');
      expect(session.clientFirstMessage).toStrictEqual(
        `n,,n=alice,r=${session.nonce}`,
      );
    });
  });

  describe('continueSession()', () => {
    function freshSession() {
      return SASL.createSession('alice', 'SCRAM-SHA-256');
    }

    it('should reject when the server-first-message carries no nonce', async () => {
      const session = freshSession();
      await expect(
        SASL.continueSession(session, 'pw', 's=c2FsdA==,i=4096'),
      ).rejects.toThrow(/nonce missing/);
    });

    it('should reject when the server-first-message carries no salt', async () => {
      const session = freshSession();
      await expect(
        SASL.continueSession(session, 'pw', `r=${session.nonce}xyz,i=4096`),
      ).rejects.toThrow(/salt missing/);
    });

    it('should reject when the server-first-message carries no iteration count', async () => {
      const session = freshSession();
      await expect(
        SASL.continueSession(session, 'pw', `r=${session.nonce}xyz,s=c2FsdA==`),
      ).rejects.toThrow(/iteration missing/);
    });

    it("should reject when the server's nonce does not extend the client's own", async () => {
      const session = freshSession();
      await expect(
        SASL.continueSession(
          session,
          'pw',
          'r=completely-different-nonce,s=c2FsdA==,i=4096',
        ),
      ).rejects.toThrow(/Server nonce does not start with client nonce/);
    });

    it('should ignore an unrecognized attribute in the server-first-message', async () => {
      const session = freshSession();
      // 'x=' is not one of r/s/i - the switch's default case, harmlessly
      // skipped, must not stop the real fields from still being read.
      await expect(
        SASL.continueSession(
          session,
          'pw',
          `x=unused,r=${session.nonce}xyz,s=c2FsdA==,i=4096`,
        ),
      ).resolves.toBeUndefined();
      expect(session.clientFinalMessage).toBeDefined();
    });

    it('should compute a client-final-message once nonce/salt/iteration are all present', async () => {
      const session = freshSession();
      await SASL.continueSession(
        session,
        'correct horse battery staple',
        `r=${session.nonce}xyz,s=c2FsdA==,i=4096`,
      );
      expect(session.clientFinalMessage).toMatch(
        /^c=biws,r=.+,p=.+$/, // c=base64("n,,"), r=<nonce>, p=<base64 proof>
      );
      expect(session.serverSignature).toBeDefined();
    });
  });

  describe('the RFC 7677 test vector', () => {
    // RFC 7677, section 3: user "user", password "pencil". The client
    // nonce is fixed so the exchange is the one the RFC prints; every
    // byte of the proof and the server signature is then determined.
    function rfcSession() {
      const session = SASL.createSession('user', 'SCRAM-SHA-256');
      session.nonce = 'rOprNGfwEbeRWgbNEkqO';
      return session;
    }
    const SERVER_FIRST =
      'r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096';

    it('should produce the client-final-message the RFC gives', async () => {
      const session = rfcSession();
      await SASL.continueSession(session, 'pencil', SERVER_FIRST);
      expect(session.clientFinalMessage).toStrictEqual(
        'c=biws,r=rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0,' +
          'p=dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=',
      );
    });

    it("should accept the RFC's server-final-message and nothing else", async () => {
      const session = rfcSession();
      await SASL.continueSession(session, 'pencil', SERVER_FIRST);
      expect(() =>
        SASL.finalizeSession(
          session,
          'v=6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=',
        ),
      ).not.toThrow();
      expect(() =>
        SASL.finalizeSession(
          session,
          'v=7rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=',
        ),
      ).toThrow(/Server signature does not match/);
    });
  });

  describe('finalizeSession()', () => {
    it('should throw when the server signature does not match', async () => {
      const session = SASL.createSession('alice', 'SCRAM-SHA-256');
      await SASL.continueSession(
        session,
        'pw',
        `r=${session.nonce}xyz,s=c2FsdA==,i=4096`,
      );
      expect(() =>
        SASL.finalizeSession(session, 'v=not-the-real-signature'),
      ).toThrow(/Server signature does not match/);
    });

    it('should accept a matching server signature without throwing', async () => {
      const session = SASL.createSession('alice', 'SCRAM-SHA-256');
      await SASL.continueSession(
        session,
        'pw',
        `r=${session.nonce}xyz,s=c2FsdA==,i=4096`,
      );
      expect(() =>
        SASL.finalizeSession(session, `v=${session.serverSignature}`),
      ).not.toThrow();
    });
  });
});
