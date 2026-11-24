// sidekick-bridge is the local daemon that exposes sidekick.nvim sessions to
// paired remote clients over an encrypted channel.
package main

import (
	"flag"
	"fmt"
	"log/slog"
	"os"
)

var version = "dev"

func main() {
	showVersion := flag.Bool("version", false, "print version and exit")
	flag.Parse()

	if *showVersion {
		fmt.Printf("sidekick-bridge %s\n", version)
		return
	}

	slog.Info("sidekick-bridge starting", "version", version)
	slog.Info("no functionality implemented yet")
	os.Exit(0)
}
