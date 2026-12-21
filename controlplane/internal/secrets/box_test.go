package secrets

import (
	"strings"
	"testing"
)

func TestBoxRoundTrip(t *testing.T) {
	box, err := NewBox("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
	if err != nil {
		t.Fatalf("NewBox: %v", err)
	}
	encrypted, err := box.Encrypt("super-secret-value")
	if err != nil {
		t.Fatalf("Encrypt: %v", err)
	}
	if strings.Contains(encrypted, "super-secret-value") {
		t.Fatal("ciphertext contains plaintext")
	}
	decrypted, err := box.Decrypt(encrypted)
	if err != nil {
		t.Fatalf("Decrypt: %v", err)
	}
	if decrypted != "super-secret-value" {
		t.Fatalf("decrypted = %q", decrypted)
	}
}

func TestBoxRejectsBadKey(t *testing.T) {
	if _, err := NewBox("not-base64!"); err == nil {
		t.Fatal("expected error for invalid base64")
	}
	if _, err := NewBox("AAECAwQFBgcICQoLDA0ODw=="); err == nil {
		t.Fatal("expected error for short key")
	}
}

func TestBoxRejectsTampering(t *testing.T) {
	box, err := NewBox("AAECAwQFBgcICQoLDA0ODxAREhMUFRYXGBkaGxwdHh8=")
	if err != nil {
		t.Fatalf("NewBox: %v", err)
	}
	encrypted, err := box.Encrypt("value")
	if err != nil {
		t.Fatalf("Encrypt: %v", err)
	}
	tampered := []byte(encrypted)
	tampered[len(tampered)-1] ^= 1
	if _, err := box.Decrypt(string(tampered)); err == nil {
		t.Fatal("expected error for tampered ciphertext")
	}
}
