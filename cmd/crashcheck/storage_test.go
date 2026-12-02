package main

import (
	"context"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func storageBinary(t *testing.T) string {
	t.Helper()
	bin := os.Getenv("DURABLELOG_TEST_BIN")
	if bin == "" {
		t.Skip("set DURABLELOG_TEST_BIN to the compiled broker's absolute path")
	}
	return bin
}

func send(t *testing.T, b *broker, command string) {
	t.Helper()
	if _, err := fmt.Fprintln(b.input, command); err != nil {
		t.Fatal(err)
	}
}

func expect(t *testing.T, b *broker, want string) {
	t.Helper()
	reply, err := b.read()
	if err != nil {
		t.Fatal(err)
	}
	if reply != want {
		t.Fatalf("expected reply length %d, got %d (first 60 bytes: %q)", len(want), len(reply), reply[:min(60, len(reply))])
	}
}

func openStorage(t *testing.T, ctx context.Context, executable string, size int, args ...string) *broker {
	t.Helper()
	b, got, err := start(ctx, executable, args...)
	if err != nil {
		t.Fatal(err)
	}
	if got != size {
		b.stop()
		t.Fatalf("expected %d records on startup, got %d", size, got)
	}
	return b
}

func TestSegmentStorageAcrossProcessRestart(t *testing.T) {
	executable := storageBinary(t)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	dir := t.TempDir()
	args := []string{"--segments", dir, "65552"}
	full := strings.Repeat("ff", 65536)
	func() {
		b := openStorage(t, ctx, executable, 0, args...)
		defer b.stop()
		send(t, b, "BATCH 01 "+full+" -")
		expect(t, b, "BATCHED 0 3")
		send(t, b, "BATCH 02 +1")
		expect(t, b, "ERR invalid command or arguments")
	}()

	func() {
		b := openStorage(t, ctx, executable, 3, args...)
		defer b.stop()
		send(t, b, "RANGE 0 4")
		expect(t, b, "ROWS 3")
		expect(t, b, "ROW 0 01")
		expect(t, b, "ROW 1 "+full)
		expect(t, b, "ROW 2 -")
		send(t, b, "TRUNCATE 1")
		expect(t, b, "TRUNCATED 1")
		send(t, b, "BATCH 020a00")
		expect(t, b, "BATCHED 1 1")
	}()

	b := openStorage(t, ctx, executable, 2, args...)
	defer b.stop()
	send(t, b, "RANGE 0 2")
	expect(t, b, "ROWS 2")
	expect(t, b, "ROW 0 01")
	expect(t, b, "ROW 1 020a00")
}

// This records the legacy PUT behavior that replicated request IDs must fix.
func TestLegacyPutDuplicatesAfterLostReply(t *testing.T) {
	executable := storageBinary(t)
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	path := filepath.Join(t.TempDir(), "events.log")
	func() {
		b := openStorage(t, ctx, executable, 0, path)
		defer b.stop()
		send(t, b, "PUT order-481")
		// The harness sees the response to establish the crash point. The
		// simulated application discards it and retries without an offset.
		expect(t, b, "ACK 0")
	}()
	b := openStorage(t, ctx, executable, 1, path)
	defer b.stop()
	send(t, b, "PUT order-481")
	expect(t, b, "ACK 1")
	send(t, b, "GET 0")
	expect(t, b, "DATA order-481")
	send(t, b, "GET 1")
	expect(t, b, "DATA order-481")
}
