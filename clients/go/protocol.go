package refhir

import "encoding/json"

// Wire messages for /sync. Field names match crates/server/src/sync.rs.

type modifyQuerySet struct {
	Type          string         `json:"type"`
	BaseVersion   uint64         `json:"baseVersion"`
	NewVersion    uint64         `json:"newVersion"`
	Modifications []modification `json:"modifications"`
	// Resumable asks the server for a session id, so that a later connection can resume this one.
	Resumable bool `json:"resumable,omitempty"`
}

type resumeMessage struct {
	Type    string         `json:"type"`
	Session string         `json:"session"`
	Version uint64         `json:"version"`
	Queries []resumedQuery `json:"queries"`
}

type resumedQuery struct {
	QueryID uint64          `json:"queryId"`
	UdfPath string          `json:"udfPath"`
	Args    json.RawMessage `json:"args"`
}

type modification struct {
	Type    string          `json:"type"`
	QueryID uint64          `json:"queryId"`
	UdfPath string          `json:"udfPath,omitempty"`
	Args    json.RawMessage `json:"args,omitempty"`
}

type mutationMessage struct {
	Type      string          `json:"type"`
	RequestID uint64          `json:"requestId"`
	UdfPath   string          `json:"udfPath"`
	Args      json.RawMessage `json:"args"`
	// Assumptions the server checks in the mutation's transaction, when there are any.
	Assumptions json.RawMessage `json:"assumptions,omitempty"`
}

// serverMessage holds the fields of every message the server sends, so that each frame is decoded
// once. Type says which of them are set.
type serverMessage struct {
	Type string `json:"type"`

	// Transition.
	StartVersion  uint64              `json:"startVersion"`
	EndVersion    uint64              `json:"endVersion"`
	Modifications []stateModification `json:"modifications"`
	Session       string              `json:"session"`
	Resumed       bool                `json:"resumed"`

	// MutationResponse.
	RequestID uint64          `json:"requestId"`
	Success   bool            `json:"success"`
	Result    json.RawMessage `json:"result"`
	TS        json.RawMessage `json:"ts"`
}

type stateModification struct {
	Type    string          `json:"type"`
	QueryID uint64          `json:"queryId"`
	Value   json.RawMessage `json:"value"`
	Error   string          `json:"error"`
	Code    string          `json:"code"`
}

type fatalError struct {
	Type    string `json:"type"`
	Message string `json:"message"`
}

func marshalArgs(args map[string]any) (json.RawMessage, error) {
	if args == nil {
		return json.RawMessage(`{}`), nil
	}
	return json.Marshal(args)
}
