// Command sace-adapter-go is the SACE language adapter sidecar for Go.
//
// The SACE core spawns it (`--adapter go=sace-adapter-go`) and talks one JSON request/response
// per line over stdin/stdout (see internal/protocol). It exits 0 when stdin reaches EOF (the
// client's graceful-shutdown signal) or on a `shutdown` request, and runs every registered
// cleanup hook (temp type-check mirrors, child processes) on EOF, SIGTERM and SIGINT.
//
// backends.go registers one bridge per protocol role (bridge_*.go adapt the internal/extract,
// contract, refs, check, project and rename packages to the wire types of internal/protocol), so
// the binary answers all twelve core methods. Build with `-tags sace_nobackends` for the bare
// protocol loop (every backend-dependent method then fails closed).
package main

import (
	"fmt"
	"os"
	"os/signal"
	"syscall"

	"github.com/brytoncooper/sace/adapters/go/internal/protocol"
	"github.com/brytoncooper/sace/adapters/go/internal/server"
)

func main() {
	os.Exit(run(os.Args[1:]))
}

func run(args []string) int {
	for _, a := range args {
		switch a {
		case "--version", "-version":
			fmt.Printf("%s %s (%s)\n", protocol.AdapterName, protocol.AdapterVersion, protocol.ProtocolVersion)
			return 0
		case "--help", "-help", "-h":
			fmt.Fprintf(os.Stderr, "usage: %s [--version]\n\nSpeaks the SACE stdio adapter protocol on stdin/stdout.\n", protocol.AdapterName)
			return 0
		default:
			fmt.Fprintf(os.Stderr, "%s: unknown argument %q\n", protocol.AdapterName, a)
			return 2
		}
	}

	sigs := make(chan os.Signal, 1)
	signal.Notify(sigs, syscall.SIGTERM, syscall.SIGINT)
	defer signal.Stop(sigs)

	srv := server.New(protocol.Registered())
	done := make(chan error, 1)
	go func() { done <- srv.Serve(os.Stdin, os.Stdout) }()

	select {
	case err := <-done:
		protocol.RunShutdownHooks()
		if err != nil {
			fmt.Fprintf(os.Stderr, "[%s] %v\n", protocol.AdapterName, err)
			return 1
		}
		return 0
	case sig := <-sigs:
		protocol.RunShutdownHooks()
		if s, ok := sig.(syscall.Signal); ok {
			return 128 + int(s)
		}
		return 1
	}
}
