// sidekick-relay is the public relay server that forwards encrypted frames
// between paired clients without being able to decode them.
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
		fmt.Printf("sidekick-relay %s\n", version)
		return
	}

	slog.Info("sidekick-relay starting", "version", version)
	slog.Info("no functionality implemented yet")
	os.Exit(0)
}
