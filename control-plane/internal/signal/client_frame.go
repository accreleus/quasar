package signal

import (
	"bytes"
	"encoding/json"
	"io"
	"strings"
)

// frameRefusal is a well-formed client frame the relay will not forward: reason
// is the log token, detail the close reason the client reads.
type frameRefusal struct{ reason, detail string }

func (r *frameRefusal) Error() string { return r.detail }

var (
	refusedSDPAttribute   = &frameRefusal{"sdp-unsupported-attribute", "unsupported SDP attribute"}
	refusedSDPNotString   = &frameRefusal{"sdp-not-a-string", "sdp must be a string"}
	refusedRepeatedMember = &frameRefusal{"repeated-member", "repeated JSON member"}
)

// unsupportedSDPAttribute is matched as a bare substring of every decoded
// string, in any letter case. That must never be looser than the host's SDP
// parser, which skips blanks before a line and before an attribute name; no
// frame a client sends today holds it anywhere.
const unsupportedSDPAttribute = "key-mgmt"

// inspectClientFrame decides whether a valid-JSON client frame may be relayed.
// It never rewrites: a frame passes untouched or is refused whole.
//
// Nothing here depends on the frame's type, and member names are compared by
// hand: encoding/json matches struct fields ignoring case and the host's parser
// does not. A repeated top-level member is refused because the two may not pick
// the same copy, so a frame judged by one must never reach the host carrying
// another.
func inspectClientFrame(frame []byte) error {
	// Every string at every depth, member names and repeated members included.
	dec := json.NewDecoder(bytes.NewReader(frame))
	dec.UseNumber() // never parsed, so no number can fail the walk
	for {
		tok, err := dec.Token()
		if err == io.EOF {
			break
		}
		if err != nil {
			return errFrameNotJSON
		}
		if s, ok := tok.(string); ok && strings.Contains(strings.ToLower(s), unsupportedSDPAttribute) {
			return refusedSDPAttribute
		}
	}

	dec = json.NewDecoder(bytes.NewReader(frame))
	if tok, err := dec.Token(); err != nil {
		return errFrameNotJSON
	} else if tok != json.Delim('{') {
		return nil // no member names to repeat, and the walk above covered its strings
	}
	seen := make(map[string]struct{}, 8)
	for dec.More() {
		tok, err := dec.Token()
		name, ok := tok.(string)
		if err != nil || !ok {
			return errFrameNotJSON
		}
		name = strings.ToLower(name)
		if _, repeated := seen[name]; repeated {
			return refusedRepeatedMember
		}
		seen[name] = struct{}{}
		var value json.RawMessage
		if err := dec.Decode(&value); err != nil {
			return errFrameNotJSON
		}
		if name == "sdp" && (len(value) == 0 || value[0] != '"') {
			return refusedSDPNotString
		}
	}
	return nil
}
