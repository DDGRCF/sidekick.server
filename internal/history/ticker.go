package history

import "time"

func fsnotifyTicker(ms int) *time.Ticker {
	return time.NewTicker(time.Duration(ms) * time.Millisecond)
}
