package history

import (
	"bufio"
	"bytes"
	"fmt"
	"io"
	"os"
	"syscall"

	sidekickv1 "github.com/DDGRCF/sidekick.server/gen/go/sidekick/v1"
)

const maxIncrementalLineBytes = 16 * 1024 * 1024

type incrementalParser interface {
	PrepareAppend()
	Consume([]byte) error
	Snapshot() ([]*sidekickv1.Message, []string)
}

func fileInode(info os.FileInfo) uint64 {
	if stat, ok := info.Sys().(*syscall.Stat_t); ok {
		return stat.Ino
	}
	return 0
}

// readIncrementalLines consumes only newline-terminated records. A trailing
// partial record stays behind the committed offset until its newline arrives.
func readIncrementalLines(path string, offset int64, consume func([]byte) error) (int64, error) {
	f, err := os.Open(path)
	if err != nil {
		return offset, err
	}
	defer func() {
		_ = f.Close()
	}()
	if _, err := f.Seek(offset, io.SeekStart); err != nil {
		return offset, err
	}
	reader := bufio.NewReaderSize(f, 64*1024)
	for {
		line, readErr := reader.ReadBytes('\n')
		if len(line) > maxIncrementalLineBytes {
			return offset, fmt.Errorf("jsonl line exceeds %d bytes", maxIncrementalLineBytes)
		}
		if readErr == io.EOF {
			return offset, nil
		}
		if readErr != nil {
			return offset, readErr
		}
		rawLen := len(line)
		line = bytes.TrimSpace(line)
		if len(line) > 0 {
			if err := consume(line); err != nil {
				return offset, err
			}
		}
		offset += int64(rawLen)
	}
}

func incrementalAnchor(path string, offset int64) []byte {
	const size = 256
	if offset <= 0 {
		return nil
	}
	start := offset - size
	if start < 0 {
		start = 0
	}
	f, err := os.Open(path)
	if err != nil {
		return nil
	}
	defer func() {
		_ = f.Close()
	}()
	if _, err := f.Seek(start, io.SeekStart); err != nil {
		return nil
	}
	anchor := make([]byte, offset-start)
	if _, err := io.ReadFull(f, anchor); err != nil {
		return nil
	}
	return anchor
}

func incrementalAnchorMatches(path string, offset int64, anchor []byte) bool {
	if len(anchor) == 0 {
		return true
	}
	current := incrementalAnchor(path, offset)
	return bytes.Equal(current, anchor)
}

func loadOrParseIncremental(
	provider, path string,
	newState func() incrementalParser,
) ([]*sidekickv1.Message, []string, error) {
	key := provider + "\x00" + path
	info1, statErr := os.Stat(path)
	if statErr == nil {
		if msgs, extra, ok := parsedTranscriptCache.get(key, info1.Size(), info1.ModTime().UnixNano()); ok {
			return msgs, extra, nil
		}
	}

	transcriptFlightMu.Lock()
	if f, ok := transcriptFlights[key]; ok {
		transcriptFlightMu.Unlock()
		<-f.done
		return f.msgs, f.extra, f.err
	}
	f := &transcriptFlight{done: make(chan struct{})}
	transcriptFlights[key] = f
	transcriptFlightMu.Unlock()

	defer func() {
		transcriptFlightMu.Lock()
		if transcriptFlights[key] == f {
			delete(transcriptFlights, key)
		}
		transcriptFlightMu.Unlock()
		close(f.done)
	}()

	if statErr == nil {
		if infoNow, errNow := os.Stat(path); errNow == nil {
			if msgs, extra, ok := parsedTranscriptCache.get(key, infoNow.Size(), infoNow.ModTime().UnixNano()); ok {
				f.msgs, f.extra = msgs, extra
				return msgs, extra, nil
			}
			info1 = infoNow
		}
	}

	if statErr == nil {
		if cached, ok := parsedTranscriptCache.entry(key); ok && cached.state != nil && cached.inode == fileInode(info1) && info1.Size() > cached.offset && incrementalAnchorMatches(path, cached.offset, cached.anchor) {
			state := cached.state
			state.PrepareAppend()
			offset, readErr := readIncrementalLines(path, cached.offset, state.Consume)
			if readErr == nil {
				if info2, err2 := os.Stat(path); err2 == nil && fileInode(info2) == cached.inode && info2.Size() >= offset {
					msgs, extra := state.Snapshot()
					parsedTranscriptCache.putIncremental(key, offset, info2.ModTime().UnixNano(), cached.inode, offset, incrementalAnchor(path, offset), msgs, extra, state)
					f.msgs, f.extra = msgs, extra
					return msgs, extra, nil
				}
			}
		}
	}

	state := newState()
	offset, err := readIncrementalLines(path, 0, state.Consume)
	if err != nil {
		f.err = err
		return nil, nil, err
	}
	msgs, extra := state.Snapshot()
	if statErr == nil {
		if info2, err2 := os.Stat(path); err2 == nil {
			parsedTranscriptCache.putIncremental(key, offset, info2.ModTime().UnixNano(), fileInode(info2), offset, incrementalAnchor(path, offset), msgs, extra, state)
		}
	}
	f.msgs, f.extra = msgs, extra
	return msgs, extra, nil
}
