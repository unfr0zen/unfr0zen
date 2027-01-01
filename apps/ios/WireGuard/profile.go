package main

import (
	"encoding/base64"
	"encoding/hex"
	"errors"
	"net"
	"net/netip"
	"strconv"
	"strings"
)

type profile struct {
	local                          netip.Addr
	private, public, psk, endpoint string
	port                           uint16
	mtu                            int
}

var invalid = errors.New("invalid or unsupported WireGuard configuration")

// Accept a single wg-quick peer. Never apply DNS, routes, scripts or system
// interface settings from the file. The only possible inner route is host/32.
func parse(raw, host string) (profile, error) {
	var p profile
	target, err := netip.ParseAddr(host)
	if err != nil || !target.Is4() || !target.IsPrivate() || len(raw) > 32768 || strings.ContainsRune(raw, 0) {
		return p, invalid
	}
	section := ""
	fields := map[string]string{}
	for _, line := range strings.Split(raw, "\n") {
		line, _, _ = strings.Cut(line, "#")
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		if line == "[Interface]" && section == "" || line == "[Peer]" && section == "[Interface]" {
			section = line
			continue
		}
		k, v, ok := strings.Cut(line, "=")
		k, v = strings.TrimSpace(k), strings.TrimSpace(v)
		if !ok || v == "" || fields[k] != "" {
			return p, invalid
		}
		switch section + k {
		case "[Interface]PrivateKey", "[Interface]Address", "[Interface]DNS", "[Interface]MTU", "[Interface]ListenPort",
			"[Peer]PublicKey", "[Peer]PresharedKey", "[Peer]Endpoint", "[Peer]AllowedIPs", "[Peer]PersistentKeepalive":
			fields[k] = v
		default:
			return p, invalid
		}
	}
	for k, out := range map[string]*string{"PrivateKey": &p.private, "PublicKey": &p.public, "PresharedKey": &p.psk} {
		if k == "PresharedKey" && fields[k] == "" {
			continue
		}
		b, err := base64.StdEncoding.DecodeString(fields[k])
		if err != nil || len(b) != 32 || string(b) == string(make([]byte, 32)) {
			return p, invalid
		}
		*out = hex.EncodeToString(b)
	}
	for _, part := range strings.Split(fields["Address"], ",") {
		addr := strings.TrimSpace(part)
		if !strings.Contains(addr, "/") {
			addr += "/32"
		}
		prefix, err := netip.ParsePrefix(addr)
		if err != nil {
			return p, invalid
		}
		if prefix.Addr().Is4() && !p.local.IsValid() {
			p.local = prefix.Addr()
		}
	}
	if !p.local.IsValid() || p.local == target || !p.local.IsGlobalUnicast() {
		return p, invalid
	}
	allowed := false
	for _, part := range strings.Split(fields["AllowedIPs"], ",") {
		prefix, err := netip.ParsePrefix(strings.TrimSpace(part))
		if err != nil {
			return p, invalid
		}
		allowed = allowed || prefix.Contains(target)
	}
	server, port, err := net.SplitHostPort(fields["Endpoint"])
	if !allowed || err != nil || server == "" || strings.ContainsAny(server, " /\\\t\r%") {
		return p, invalid
	}
	number, err := strconv.ParseUint(port, 10, 16)
	if err != nil || number == 0 {
		return p, invalid
	}
	p.endpoint, p.port = server, uint16(number)
	p.mtu = 1280
	if fields["MTU"] != "" {
		p.mtu, err = strconv.Atoi(fields["MTU"])
		if err != nil || p.mtu < 576 || p.mtu > 1500 {
			return p, invalid
		}
	}
	return p, nil
}
