package history

import (
	"context"
	"crypto/sha256"
	"os"
	"path/filepath"
	"syscall"
	"time"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
	"github.com/fsnotify/fsnotify"
	"google.golang.org/protobuf/proto"
)

func messageDigest(m *sidekickv1.Message) [32]byte {
	raw, _ := proto.MarshalOptions{Deterministic: true}.Marshal(m)
	return sha256.Sum256(raw)
}

type fileSig struct {
	size  int64
	ino   uint64
	exist bool
}

func statSig(path string) fileSig {
	info, err := os.Stat(path)
	if err != nil {
		return fileSig{exist: false}
	}
	var ino uint64
	if st, ok := info.Sys().(*syscall.Stat_t); ok {
		ino = st.Ino
	}
	return fileSig{size: info.Size(), ino: ino, exist: true}
}

// watchJSONLFile watches path using fsnotify + a 100ms fallback ticker and calls
// readMsgs whenever the file changes. If the file shrinks or changes inode (or
// emits fewer/rewritten messages), Event{Reset: true} is sent before reloading.
func watchJSONLFile(ctx context.Context, path string, readMsgs func() ([]*sidekickv1.Message, error)) (<-chan Event, error) {
	ch := make(chan Event, 32)
	watcher, err := fsnotify.NewWatcher()
	if err != nil {
		return nil, err
	}
	dir := filepath.Dir(path)
	_ = watcher.Add(dir)
	_ = watcher.Add(path)

	prevSig := statSig(path)
	initial, err := readMsgs()
	if err != nil {
		_ = watcher.Close()
		return nil, err
	}
	sentDigests := make(map[uint64][32]byte, len(initial))
	for _, m := range initial {
		sentDigests[m.Seq] = messageDigest(m)
	}
	prevCount := len(initial)

	go func() {
		defer close(ch)
		defer func() {
			_ = watcher.Close()
		}()

		ticker := time.NewTicker(80 * time.Millisecond)
		defer ticker.Stop()

		check := func() {
			cur := statSig(path)
			if !cur.exist {
				return
			}
			truncated := prevSig.exist && (cur.size < prevSig.size || (prevSig.ino != 0 && cur.ino != 0 && cur.ino != prevSig.ino))
			changed := truncated || !prevSig.exist || cur.size != prevSig.size
			if !changed {
				return
			}
			prevSig = cur

			msgs, err := readMsgs()
			if err != nil {
				select {
				case ch <- Event{Err: err}:
				case <-ctx.Done():
				}
				return
			}
			if truncated || len(msgs) < prevCount {
				clear(sentDigests)
				select {
				case ch <- Event{Reset: true}:
				case <-ctx.Done():
					return
				}
			}
			for _, m := range msgs {
				d := messageDigest(m)
				if prev, ok := sentDigests[m.Seq]; !ok || prev != d {
					select {
					case ch <- Event{Message: m}:
					case <-ctx.Done():
						return
					}
					sentDigests[m.Seq] = d
				}
			}
			prevCount = len(msgs)
		}

		for {
			select {
			case <-ctx.Done():
				return
			case ev, ok := <-watcher.Events:
				if !ok {
					return
				}
				if filepath.Clean(ev.Name) == filepath.Clean(path) {
					if ev.Has(fsnotify.Create) {
						_ = watcher.Add(path)
					}
					check()
				}
			case err, ok := <-watcher.Errors:
				if !ok {
					return
				}
				select {
				case ch <- Event{Err: err}:
				case <-ctx.Done():
					return
				}
			case <-ticker.C:
				check()
			}
		}
	}()

	return ch, nil
}
