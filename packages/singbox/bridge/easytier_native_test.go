//go:build easytier_native

package main

// The native engine's end-to-end check needs a live EasyTier network, so it
// is opt-in: KITTY_EASYTIER_TEST_CONFIG points at a TOML the way renderTOML
// produces (instance_name = "kitty-pro"), KITTY_EASYTIER_TEST_URL at an HTTP
// URL on the overlay. Without them the test skips; CI keeps building both
// cores but only runs this one on a developer machine with a network.

import (
	"context"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"os"
	"strings"
	"testing"
	"time"
)

func TestEasyTierNativeOverlayRoundTrip(t *testing.T) {
	configPath := os.Getenv("KITTY_EASYTIER_TEST_CONFIG")
	targetURL := os.Getenv("KITTY_EASYTIER_TEST_URL")
	if configPath == "" || targetURL == "" {
		t.Skip("set KITTY_EASYTIER_TEST_CONFIG and KITTY_EASYTIER_TEST_URL to run against a live overlay")
	}
	config, err := os.ReadFile(configPath)
	if err != nil {
		t.Fatalf("read test config: %v", err)
	}
	if !strings.Contains(string(config), `instance_name = "`+easyTierInstanceName+`"`) {
		t.Fatalf("test config must use instance_name = %q", easyTierInstanceName)
	}

	if err := easyTierNative.start(string(config)); err != nil {
		t.Fatalf("start native core: %v", err)
	}
	defer easyTierNative.stop()
	// Two starts in a row prove the reload path: the second must replace
	// the first instance instead of failing on a duplicate name or racing
	// the old instance's asynchronous removal hook.
	if err := easyTierNative.start(string(config)); err != nil {
		t.Fatalf("restart native core: %v", err)
	}

	host := overlayTestHost(t, targetURL)
	ctx, cancel := context.WithTimeout(context.Background(), 60*time.Second)
	defer cancel()
	if os.Getenv("KITTY_EASYTIER_TEST_SETTLE") != "" {
		settle, _ := time.ParseDuration(os.Getenv("KITTY_EASYTIER_TEST_SETTLE"))
		time.Sleep(settle)
	}
	address, err := waitForOverlayHost(ctx, host)
	if err != nil {
		t.Fatalf("resolve overlay host %q: %v", host, err)
	}
	t.Logf("overlay host %s resolved to %s", host, address)

	client := &http.Client{
		Timeout: 20 * time.Second,
		Transport: &http.Transport{
			DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
				_, port, err := net.SplitHostPort(addr)
				if err != nil {
					return nil, err
				}
				return easyTierNative.dialTCP(ctx, net.JoinHostPort(address.String(), port))
			},
		},
	}
	response, err := client.Get(targetURL)
	if err != nil {
		t.Fatalf("overlay HTTP request: %v", err)
	}
	defer response.Body.Close()
	body, err := io.ReadAll(io.LimitReader(response.Body, 1<<20))
	if err != nil {
		t.Fatalf("read overlay response: %v", err)
	}
	if response.StatusCode != http.StatusOK {
		t.Fatalf("overlay HTTP status = %d, body %q", response.StatusCode, body)
	}

	logOverlayRoutes(t)
	info, _ := easyTierNative.runningInfo()
	if info != nil {
		t.Logf("my hostname=%q ipv4=%s", info.MyNodeInfo.Hostname, easyTierIPv4FromUint32(info.MyNodeInfo.VirtualIPv4.Address.Addr))
	}

	// A read deadline must surface as a timeout, not hang: the test server
	// answers once per connection, so a second read parks until deadline.
	conn, err := easyTierNative.dialTCP(context.Background(), address.String()+overlayTestPort(t, targetURL))
	if err != nil {
		t.Fatalf("dial for deadline check: %v", err)
	}
	defer conn.Close()
	if err := conn.SetReadDeadline(time.Now().Add(300 * time.Millisecond)); err != nil {
		t.Fatalf("set read deadline: %v", err)
	}
	buffer := make([]byte, 1)
	if _, err := conn.Read(buffer); err == nil {
		t.Fatal("read past deadline unexpectedly succeeded")
	}

	// The session must survive the timed-out read: another request works.
	response2, err := client.Get(targetURL)
	if err != nil {
		t.Fatalf("overlay request after deadline: %v", err)
	}
	response2.Body.Close()
	if response2.StatusCode != http.StatusOK {
		t.Fatalf("post-deadline status = %d", response2.StatusCode)
	}
}

func overlayTestHost(t *testing.T, targetURL string) string {
	t.Helper()
	trimmed := strings.TrimPrefix(strings.TrimPrefix(targetURL, "http://"), "https://")
	host, _, err := net.SplitHostPort(trimmed)
	if err != nil {
		host = strings.SplitN(trimmed, "/", 2)[0]
	}
	return host
}

func overlayTestPort(t *testing.T, targetURL string) string {
	t.Helper()
	trimmed := strings.TrimPrefix(strings.TrimPrefix(targetURL, "http://"), "https://")
	_, port, err := net.SplitHostPort(strings.SplitN(trimmed, "/", 2)[0])
	if err != nil {
		return ":80"
	}
	return ":" + port
}

func waitForOverlayHost(ctx context.Context, host string) (netip.Addr, error) {
	if address, err := netip.ParseAddr(host); err == nil {
		return address, nil
	}
	engine := &easyTierNativeEngine{}
	for {
		address, err := engine.overlayHost(ctx, host, easyTierDefaultZone)
		if err == nil {
			return address, nil
		}
		select {
		case <-ctx.Done():
			return netip.Addr{}, fmt.Errorf("last resolve error: %w", err)
		case <-time.After(time.Second):
		}
	}
}

func logOverlayRoutes(t *testing.T) {
	t.Helper()
	info, err := easyTierNative.runningInfo()
	if err != nil {
		t.Logf("collect routes: %v", err)
		return
	}
	for _, route := range info.Routes {
		t.Logf("route %s (%s) cost %d", route.Hostname,
			easyTierIPv4FromUint32(route.IPv4Addr.Address.Addr), route.Cost)
	}
}
