package main

import (
	"context"
	"crypto/ecdh"
	"crypto/rand"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/netip"
	"strings"
	"testing"
	"time"

	"golang.zx2c4.com/wireguard/conn"
	"golang.zx2c4.com/wireguard/device"
	"golang.zx2c4.com/wireguard/tun/netstack"
)

const thermostat = "192.168.248.42"

// Both endpoints live entirely in userspace. Only encrypted UDP crosses
// the loopback interface. No router, thermostat or real keys are needed.
func fixture(t *testing.T) (string, string) {
	t.Helper()
	client, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	server, err := ecdh.X25519().GenerateKey(rand.Reader)
	if err != nil {
		t.Fatal(err)
	}
	tun, stack, err := netstack.CreateNetTUN([]netip.Addr{netip.MustParseAddr(thermostat)}, nil, 1280)
	if err != nil {
		t.Fatal(err)
	}
	dev := device.NewDevice(tun, conn.NewDefaultBind(), device.NewLogger(device.LogLevelSilent, ""))
	t.Cleanup(dev.Close)
	config := fmt.Sprintf("private_key=%x\npublic_key=%x\nallowed_ip=10.4.0.2/32\n", server.Bytes(), client.PublicKey().Bytes())
	if err := dev.IpcSet(config); err != nil {
		t.Fatal(err)
	}
	if err := dev.Up(); err != nil {
		t.Fatal(err)
	}
	state, err := dev.IpcGet()
	if err != nil {
		t.Fatal(err)
	}
	_, port, _ := strings.Cut(state, "listen_port=")
	port, _, _ = strings.Cut(port, "\n")
	listener, err := stack.ListenTCPAddrPort(netip.MustParseAddrPort(thermostat + ":8443"))
	if err != nil {
		t.Fatal(err)
	}
	api := httptest.NewUnstartedServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		if r.URL.Path != "/api/v1/state" || r.Header.Get("Authorization") != "Bearer test" {
			w.WriteHeader(401)
			return
		}
		if r.Method == "PUT" {
			data, _ := io.ReadAll(r.Body)
			if string(data) != `{"target":"21"}` {
				w.WriteHeader(409)
				return
			}
		}
		io.WriteString(w, `{"target":21,"mode":"heat","name":"Test","preset":"none"}`)
	}))
	api.Listener.Close()
	api.Listener = listener
	api.StartTLS()
	t.Cleanup(api.Close)
	hash := sha256.Sum256(api.Certificate().Raw)
	raw := fmt.Sprintf(`[Interface]
Address = 10.4.0.2/32, fd00::3/128
PrivateKey = %s
DNS = 10.4.0.1
[Peer]
PublicKey = %s
Endpoint = 127.0.0.1:%s
AllowedIPs = 0.0.0.0/0, ::/0
PersistentKeepalive = 25
`, base64.StdEncoding.EncodeToString(client.Bytes()), base64.StdEncoding.EncodeToString(server.PublicKey().Bytes()), port)
	return raw, hex.EncodeToString(hash[:])
}

func TestTunnel(t *testing.T) {
	raw, pin := fixture(t)
	p, err := parse(raw, thermostat)
	if err != nil {
		t.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 8*time.Second)
	defer cancel()
	client, err := open(ctx, p, thermostat)
	if err != nil {
		t.Fatal(err)
	}
	defer client.device.Close()
	for _, tc := range []struct {
		pin, token, body string
		status           int
	}{
		{pin, "test", "", 200}, {pin, "test", `{"target":"21"}`, 200}, {pin, "test", "{}", 409}, {pin, "expired", "", 401}, {"wrong", "test", "", -1},
	} {
		got, data := client.state(ctx, thermostat, tc.pin, tc.token, tc.body)
		if got != tc.status || got == 200 && !strings.Contains(data, "target") {
			t.Fatalf("status %d, want %d", got, tc.status)
		}
	}
}
func TestRejectUnsupportedProfiles(t *testing.T) {
	raw, _ := fixture(t)
	for _, bad := range []string{"", raw + "[Peer]", raw + "PostUp = something", raw + "Endpoint=invalid", strings.Replace(raw, "0.0.0.0/0", "10.0.0.0/8", 1), strings.Replace(raw, "PrivateKey = ", "PrivateKey = !", 1)} {
		if _, err := parse(bad, thermostat); err == nil {
			t.Fatal("accepted invalid profile")
		}
	}
	if _, err := parse(raw, "1.1.1.1"); err == nil {
		t.Fatal("accepted public destination")
	}
}
