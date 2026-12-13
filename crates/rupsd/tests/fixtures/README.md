Test-only TLS material for the https hook tests (`daemon/hooks/tests.rs`).
Nothing here is a secret and nothing here may be used outside the tests:
the CA key was thrown away, and the leaf key is public in this repository.

- `http-test-ca.pem`: a CA, valid for about 100 years.
- `http-test-leaf.pem` and `http-test-leaf.key`: a server certificate for
  the IP address 127.0.0.1 only (no DNS name), signed by that CA, same
  validity.

Made once with `openssl` (EC P-256, SHA-256). To make new ones, create a
CA with `basicConstraints=CA:TRUE`, and a leaf with
`subjectAltName=IP:127.0.0.1` and `extendedKeyUsage=serverAuth`.
