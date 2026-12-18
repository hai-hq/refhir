Keys sealed by ReFHIR 0.0.15 (rsa 0.9, pkcs8 0.10: PBES2 with scrypt and AES-256-CBC) under the
passphrase `old passphrase`, with the same keys in clear. They protect nothing; the tests check that
a key a server stored before the move to rsa 0.10 still opens.
