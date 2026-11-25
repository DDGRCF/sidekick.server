package noise

import (
	"bytes"
	"encoding/base64"
	"encoding/json"
	"errors"
	"os"
	"path/filepath"
	"sync"
)

// ErrPinMismatch indicates a peer presented a static public key different from its pinned key.
var ErrPinMismatch = errors.New("peer static key mismatch")

// PeerStore persists pinned remote static keys (deviceID -> base64 pubkey) with mode 0600.
type PeerStore struct {
	mu    sync.RWMutex
	path  string
	peers map[string]string
}

// LoadPeerStore loads or initializes a PeerStore at path.
func LoadPeerStore(path string) (*PeerStore, error) {
	ps := &PeerStore{
		path:  path,
		peers: make(map[string]string),
	}
	if path == "" {
		return ps, nil
	}
	raw, err := os.ReadFile(path)
	if err != nil {
		if errors.Is(err, os.ErrNotExist) {
			return ps, nil
		}
		return nil, err
	}
	if len(bytes.TrimSpace(raw)) == 0 {
		return ps, nil
	}
	if err := json.Unmarshal(raw, &ps.peers); err != nil {
		return nil, err
	}
	return ps, nil
}

// Get returns the pinned raw 32-byte public key for deviceID if present.
func (p *PeerStore) Get(deviceID string) ([]byte, bool) {
	p.mu.RLock()
	defer p.mu.RUnlock()
	b64, ok := p.peers[deviceID]
	if !ok {
		return nil, false
	}
	raw, err := base64.StdEncoding.DecodeString(b64)
	if err != nil || len(raw) != 32 {
		return nil, false
	}
	return raw, true
}

// Pin saves deviceID -> pubkey (32 bytes) to disk with mode 0600.
func (p *PeerStore) Pin(deviceID string, pubkey []byte) error {
	if len(pubkey) != 32 {
		return errors.New("pubkey must be 32 bytes")
	}
	b64 := base64.StdEncoding.EncodeToString(pubkey)

	p.mu.Lock()
	defer p.mu.Unlock()
	p.peers[deviceID] = b64
	if p.path == "" {
		return nil
	}
	if err := os.MkdirAll(filepath.Dir(p.path), 0o700); err != nil {
		return err
	}
	data, err := json.MarshalIndent(p.peers, "", "  ")
	if err != nil {
		return err
	}
	return os.WriteFile(p.path, append(data, '\n'), 0o600)
}

// Verify checks that remoteStatic equals the pinned key for deviceID.
func (p *PeerStore) Verify(deviceID string, remoteStatic []byte) error {
	pinned, ok := p.Get(deviceID)
	if !ok {
		return errors.New("peer not pinned")
	}
	if !bytes.Equal(pinned, remoteStatic) {
		return ErrPinMismatch
	}
	return nil
}

// List returns a copy of pinned deviceID -> base64 pubkey mappings.
func (p *PeerStore) List() map[string]string {
	p.mu.RLock()
	defer p.mu.RUnlock()
	out := make(map[string]string, len(p.peers))
	for k, v := range p.peers {
		out[k] = v
	}
	return out
}
