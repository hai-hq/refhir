package target

import (
	"context"
	"crypto"
	"crypto/rand"
	"crypto/rsa"
	"crypto/sha256"
	"encoding/base64"
	"encoding/json"
	"fmt"
	"io"
	"math/big"
	"net/http"
	"net/url"
	"strings"
	"sync"
	"time"
)

// tokenSource holds a backend client's access token and renews it before it ends.
type tokenSource struct {
	base   string
	id     string
	key    *rsa.PrivateKey
	mu     sync.Mutex
	token  string
	expiry time.Time
}

// Token is the bearer token for the next request, or empty when SMART is off.
func (t *Target) Token(ctx context.Context) (string, error) {
	if t.token == nil {
		return "", nil
	}
	return t.token.get(ctx)
}

// signIn registers a backend client when SMART is on.
func (t *Target) signIn(ctx context.Context) error {
	if t.DCRToken == "" {
		return nil
	}
	key, err := rsa.GenerateKey(rand.Reader, 2048)
	if err != nil {
		return err
	}
	b64 := base64.RawURLEncoding.EncodeToString
	body, _ := json.Marshal(map[string]any{
		"client_name": "refhir-bench", "token_endpoint_auth_method": "private_key_jwt",
		"grant_types": []string{"client_credentials"}, "scope": "system/*.cruds",
		"jwks": map[string]any{"keys": []any{map[string]any{
			"kty": "RSA", "alg": "RS256", "use": "sig", "kid": "bench",
			"n": b64(key.N.Bytes()), "e": b64(big.NewInt(int64(key.E)).Bytes()),
		}}},
	})
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, t.Primary+"/oauth/register", strings.NewReader(string(body)))
	if err != nil {
		return err
	}
	req.Header.Set("Content-Type", "application/json")
	req.Header.Set("Authorization", "Bearer "+t.DCRToken)
	var client struct {
		ID string `json:"client_id"`
	}
	if err := oauth(req, &client); err != nil {
		return fmt.Errorf("register the benchmark's client: %w", err)
	}
	t.token = &tokenSource{base: t.Primary, id: client.ID, key: key}
	_, err = t.token.get(ctx)
	return err
}

func (s *tokenSource) get(ctx context.Context) (string, error) {
	s.mu.Lock()
	defer s.mu.Unlock()
	if time.Until(s.expiry) > time.Minute {
		return s.token, nil
	}
	b64 := base64.RawURLEncoding.EncodeToString
	now := time.Now()
	jti := make([]byte, 16)
	_, _ = rand.Read(jti)
	header, _ := json.Marshal(map[string]string{"alg": "RS256", "typ": "JWT", "kid": "bench"})
	claims, _ := json.Marshal(map[string]any{
		"iss": s.id, "sub": s.id, "aud": s.base + "/oauth/token",
		"iat": now.Unix(), "exp": now.Add(time.Minute).Unix(), "jti": b64(jti),
	})
	signed := b64(header) + "." + b64(claims)
	digest := sha256.Sum256([]byte(signed))
	signature, err := rsa.SignPKCS1v15(rand.Reader, s.key, crypto.SHA256, digest[:])
	if err != nil {
		return "", err
	}
	form := url.Values{
		"grant_type": {"client_credentials"}, "scope": {"system/*.cruds"},
		"client_assertion_type": {"urn:ietf:params:oauth:client-assertion-type:jwt-bearer"},
		"client_assertion":      {signed + "." + b64(signature)},
	}
	req, err := http.NewRequestWithContext(ctx, http.MethodPost, s.base+"/oauth/token", strings.NewReader(form.Encode()))
	if err != nil {
		return "", err
	}
	req.Header.Set("Content-Type", "application/x-www-form-urlencoded")
	var got struct {
		Token   string `json:"access_token"`
		Seconds int    `json:"expires_in"`
	}
	if err := oauth(req, &got); err != nil {
		return "", fmt.Errorf("get a token: %w", err)
	}
	s.token, s.expiry = got.Token, now.Add(time.Duration(got.Seconds)*time.Second)
	return s.token, nil
}

func oauth(req *http.Request, into any) error {
	resp, err := http.DefaultClient.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	body, err := io.ReadAll(resp.Body)
	if err != nil {
		return err
	}
	if resp.StatusCode/100 != 2 {
		return fmt.Errorf("HTTP %d: %s", resp.StatusCode, body)
	}
	return json.Unmarshal(body, into)
}
