/**
 * The server's NegotiateProtocolVersion reply, which `Connection.protocolNegotiation` holds: the
 * server did not speak the protocol minor version that was asked for, or did not recognize one of
 * the `_pq_.*` startup options, and says what it does support.
 */
export interface ProtocolNegotiation {
  /** Newest minor protocol version the server supports. */
  supportedVersionMinor: number;
  /**
   * Startup packet options this client sent that the server didn't
   * recognize - empty when the only mismatch is the protocol minor
   * version itself.
   */
  unrecognizedOptions: string[];
}
