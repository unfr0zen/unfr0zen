// The Swift bridge serializes calls on a worker queue. No OS VPN, system
// route, proxy listener or general-purpose forwarding API is installed.
package main

import "C"
import (
	"context"
	"crypto/sha256"
	"crypto/tls"
	"encoding/hex"
	"errors"
	"fmt"
	"io"
	"net"
	"net/http"
	"net/netip"
	"strings"
	"time"

	"golang.zx2c4.com/wireguard/conn"
	"golang.zx2c4.com/wireguard/device"
	"golang.zx2c4.com/wireguard/tun/netstack"
)

type tunnel struct {
	device   *device.Device
	stack    *netstack.Net
	identity [32]byte
}

var active *tunnel
var untrusted = errors.New("unrecognized thermostat")

func open(ctx context.Context, p profile, host string) (*tunnel, error) {
	ips, err := net.DefaultResolver.LookupNetIP(ctx, "ip", p.endpoint)
	if err != nil || len(ips) == 0 {
		return nil, invalid
	}
	endpoint := netip.AddrPortFrom(ips[0].Unmap(), p.port)
	tun, stack, err := netstack.CreateNetTUN([]netip.Addr{p.local}, nil, p.mtu)
	if err != nil {
		return nil, err
	}
	dev := device.NewDevice(tun, conn.NewDefaultBind(), device.NewLogger(device.LogLevelSilent, ""))
	settings := fmt.Sprintf("private_key=%s\npublic_key=%s\nendpoint=%s\nallowed_ip=%s/32\n", p.private, p.public, endpoint, host)
	if p.psk != "" {
		settings += "preshared_key=" + p.psk + "\n"
	}
	if err = dev.IpcSet(settings); err == nil {
		err = dev.Up()
	}
	if err != nil {
		dev.Close()
		return nil, err
	}
	return &tunnel{device: dev, stack: stack}, nil
}

// Use RoundTrip directly: neither redirects nor environment proxies may
// move the bearer token off the pinned connection. No automatic PUT replay.
func (t *tunnel) state(ctx context.Context, host, pin, token, body string) (int, string) {
	transport := &http.Transport{
		DialContext:            t.stack.DialContext,
		DisableKeepAlives:      true,
		DisableCompression:     true,
		MaxResponseHeaderBytes: 16384,
		TLSClientConfig: &tls.Config{
			MinVersion: tls.VersionTLS12,
			// The QR pins the exact self-signed leaf in place of public CA trust.
			InsecureSkipVerify: true,
			VerifyConnection: func(cs tls.ConnectionState) error {
				if len(cs.PeerCertificates) == 0 {
					return untrusted
				}
				hash := sha256.Sum256(cs.PeerCertificates[0].Raw)
				if hex.EncodeToString(hash[:]) != pin {
					return untrusted
				}
				return nil
			},
		},
	}
	method := "GET"
	if body != "" {
		method = "PUT"
	}
	req, err := http.NewRequestWithContext(ctx, method, "https://"+host+":8443/api/v1/state", strings.NewReader(body))
	if err != nil {
		return 0, ""
	}
	req.Header.Set("Authorization", "Bearer "+token)
	if body != "" {
		req.Header.Set("Content-Type", "application/json")
	}
	res, err := transport.RoundTrip(req)
	if errors.Is(err, untrusted) {
		return -1, ""
	}
	if err != nil {
		return 0, ""
	}
	defer res.Body.Close()
	if res.StatusCode != 200 {
		return res.StatusCode, ""
	}
	data, err := io.ReadAll(io.LimitReader(res.Body, 65537))
	if err != nil || len(data) > 65536 {
		return 0, ""
	}
	return 200, string(data)
}

//export NestValidate
func NestValidate(raw, host *C.char) C.int {
	if _, err := parse(C.GoString(raw), C.GoString(host)); err != nil {
		return 0
	}
	return 1
}

//export NestClose
func NestClose() {
	if active != nil {
		active.device.Close()
		active = nil
	}
}

//export NestState
func NestState(config, address, pin, token, body *C.char, out **C.char) C.int {
	raw, host := C.GoString(config), C.GoString(address)
	identity := sha256.Sum256([]byte(raw + "\x00" + host))
	ctx, cancel := context.WithTimeout(context.Background(), 12*time.Second)
	defer cancel()
	if active == nil || active.identity != identity {
		NestClose()
		p, err := parse(raw, host)
		if err != nil {
			return 0
		}
		active, err = open(ctx, p, host)
		if err != nil {
			return 0
		}
		active.identity = identity
	}
	status, data := active.state(ctx, host, C.GoString(pin), C.GoString(token), C.GoString(body))
	if status == 200 {
		*out = C.CString(data)
	} else if status <= 0 {
		NestClose()
	}
	return C.int(status)
}

func main() {}
