Raise the gateway upstream response-header timeout to 300 seconds while leaving
the 30-second client handshake and header-read timeouts unchanged. Response
bodies continue streaming without a body timeout.
