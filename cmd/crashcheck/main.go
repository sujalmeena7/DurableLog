// Command crashcheck exercises a broker through its public stdio protocol.
package main

import (
	"bufio"
	"context"
	"flag"
	"fmt"
	"io"
	"math/rand"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"time"
)

type broker struct {
	cmd    *exec.Cmd
	input  io.WriteCloser
	output *bufio.Scanner
}

func start(ctx context.Context, executable string, args ...string) (*broker, int, error) {
	cmd := exec.CommandContext(ctx, executable, args...)
	cmd.Stderr = os.Stderr
	input, err := cmd.StdinPipe()
	if err != nil {
		return nil, 0, err
	}
	output, err := cmd.StdoutPipe()
	if err != nil {
		input.Close()
		return nil, 0, err
	}
	if err := cmd.Start(); err != nil {
		input.Close()
		output.Close()
		return nil, 0, err
	}
	scanner := bufio.NewScanner(output)
	// A storage range can return a full 64 KiB record encoded as hex.
	scanner.Buffer(make([]byte, 4096), 2*65536+128)
	b := &broker{cmd, input, scanner}
	line, err := b.read()
	if err != nil {
		b.stop()
		return nil, 0, err
	}
	n, err := strconv.Atoi(strings.TrimPrefix(line, "READY "))
	if err != nil || line != fmt.Sprintf("READY %d", n) || n < 0 {
		b.stop()
		return nil, 0, fmt.Errorf("invalid startup reply %q", line)
	}
	return b, n, nil
}

func (b *broker) read() (string, error) {
	if b.output.Scan() {
		return b.output.Text(), nil
	}
	if err := b.output.Err(); err != nil {
		return "", err
	}
	return "", io.ErrUnexpectedEOF
}

func (b *broker) stop() {
	b.cmd.Process.Kill()
	b.input.Close()
	b.cmd.Wait()
}

func event(seed int64, offset int) string {
	return fmt.Sprintf("seed=%d/event=%d", seed, offset)
}

func scenario(ctx context.Context, executable, path string, seed int64, count, cutoff int) error {
	b, size, err := start(ctx, executable, path)
	if err != nil {
		return err
	}
	if size != 0 {
		b.stop()
		return fmt.Errorf("expected empty log")
	}

	// Keep writes in flight. The independent ACK reader decides when to kill.
	writerDone := make(chan struct{})
	go func() {
		defer close(writerDone)
		for i := 0; i < count; i++ {
			if _, err := fmt.Fprintln(b.input, "PUT", event(seed, i)); err != nil {
				return
			}
		}
	}()
	var acknowledged []string
	for i := 0; i < cutoff; i++ {
		reply, readErr := b.read()
		if readErr != nil || reply != fmt.Sprintf("ACK %d", i) {
			err = fmt.Errorf("offset %d: reply %q, read error %v", i, reply, readErr)
			break
		}
		acknowledged = append(acknowledged, event(seed, i))
	}
	b.stop()
	<-writerDone
	if err != nil {
		return err
	}

	t0 := time.Now()
	restarted, replayed, err := start(ctx, executable, path)
	if err != nil {
		return err
	}
	defer restarted.stop()
	recovery := time.Since(t0)
	if replayed < len(acknowledged) {
		return fmt.Errorf("lost ACK at offset %d (%s), ACKs=%d recovered=%d", replayed, acknowledged[replayed], len(acknowledged), replayed)
	}
	if replayed > count {
		return fmt.Errorf("unexpected record count %d", replayed)
	}
	for i := 0; i < replayed; i++ {
		if _, err := fmt.Fprintln(restarted.input, "GET", i); err != nil {
			return err
		}
		reply, err := restarted.read()
		expected := event(seed, i)
		if i < len(acknowledged) {
			expected = acknowledged[i]
		}
		if err != nil || reply != "DATA "+expected {
			return fmt.Errorf("replay offset %d: expected %q, got %q (%v)", i, expected, reply, err)
		}
	}
	fmt.Printf("PASS seed=%d acknowledged=%d recovered=%d startup_and_recovery=%s\n", seed, len(acknowledged), replayed, recovery)
	return nil
}

func run() error {
	exe := flag.String("broker", "./target/release/durablelog", "compiled Rust executable")
	seed := flag.Int64("seed", 42, "seed for crash positions")
	count := flag.Int("events", 1000, "offered records per run")
	runs := flag.Int("runs", 5, "independent process kills")
	flag.Parse()
	if *count < 2 || *runs < 1 {
		return fmt.Errorf("events must be >=2 and runs >=1")
	}
	rng := rand.New(rand.NewSource(*seed))
	for i := 0; i < *runs; i++ {
		dir, err := os.MkdirTemp("", "durablelog-")
		if err != nil {
			return err
		}
		cut := 1 + rng.Intn(*count-1)
		ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
		err = scenario(ctx, *exe, filepath.Join(dir, "events.log"), *seed+int64(i), *count, cut)
		cancel()
		if err != nil {
			return fmt.Errorf("run=%d seed=%d cutoff=%d evidence=%s: %w", i+1, *seed, cut, dir, err)
		}
		if err := os.RemoveAll(dir); err != nil {
			return err
		}
	}
	return nil
}

func main() {
	if err := run(); err != nil {
		fmt.Fprintln(os.Stderr, err)
		os.Exit(1)
	}
}
