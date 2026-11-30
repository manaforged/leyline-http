// Package cmpca loads the harness CA that every comparison client must trust.
package cmpca

import (
	"crypto/x509"
	"fmt"
	"os"
)

// Pool returns a pool holding only the CMP_CA certificate; it exits when CMP_CA is absent.
func Pool() *x509.CertPool {
	path := os.Getenv("CMP_CA")
	if path == "" {
		fmt.Fprintln(os.Stderr, "CMP_CA is not set: every comparison client verifies the origin certificate; run pki.sh or a suite script")
		os.Exit(2)
	}
	der, err := os.ReadFile(path)
	if err != nil {
		fmt.Fprintf(os.Stderr, "read CA certificate %s: %v\n", path, err)
		os.Exit(2)
	}
	pool := x509.NewCertPool()
	if pool.AppendCertsFromPEM(der) {
		return pool
	}
	cert, err := x509.ParseCertificate(der)
	if err != nil {
		fmt.Fprintf(os.Stderr, "parse CA certificate %s: %v\n", path, err)
		os.Exit(2)
	}
	pool.AddCert(cert)
	return pool
}
