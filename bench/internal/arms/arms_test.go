package arms

import (
	"strings"
	"testing"

	"github.com/hai-hq/refhir/bench/internal/target"
)

func TestVariant(t *testing.T) {
	plain, _ := Find("database")
	if v := plain.Variant(Objects{}); v.Name != target.Default.Name || v.Config != "" {
		t.Fatalf("the database arm is the default configuration: %+v", v)
	}
	tantivy, _ := Find("tantivy")
	if v := tantivy.Variant(Objects{}); !strings.Contains(v.Config, `backend = "tantivy"`) || !strings.Contains(v.Config, "{data}/search") {
		t.Fatalf("tantivy: %s", v.Config)
	}
	stream, _ := Find("commit-stream")
	if v := stream.Variant(Objects{}); len(v.Secrets) != 1 || v.Secrets[0] != "REFHIR_CLUSTER_SECRET" {
		t.Fatalf("the commit stream needs its secret: %+v", v)
	}
	s3, _ := Find("s3")
	v := s3.Variant(Objects{Region: "eu-north-1", Bucket: "b", Prefix: "bench/", Env: map[string]string{"REFHIR_S3_ACCESS_KEY_ID": "k"}})
	if strings.Contains(v.Config, "endpoint") || !strings.Contains(v.Config, `bucket = "b"`) || !strings.Contains(v.Config, `prefix = "bench/{tenant}/"`) {
		t.Fatalf("s3 on AWS has no endpoint line: %s", v.Config)
	}
	if v.Env["REFHIR_S3_ACCESS_KEY_ID"] != "k" {
		t.Fatalf("the store's keys go to the server: %+v", v.Env)
	}
	garage, _ := Find("garage")
	if v := garage.Variant(Objects{Endpoint: "http://10.0.0.5:3900"}); !strings.Contains(v.Config, `endpoint = "http://10.0.0.5:3900"`) {
		t.Fatalf("garage: %s", v.Config)
	}
	if _, err := Find("nope"); err == nil {
		t.Fatal("an unknown arm must be an error")
	}
}

func TestMissing(t *testing.T) {
	feed, _ := Find("feed")
	found := func(string) int { return 200 }
	absent := func(string) int { return 404 }
	if why := feed.Missing(nil, found); why != "" {
		t.Fatalf("a server with the feed: %s", why)
	}
	if why := feed.Missing([]string{"events"}, found); !strings.Contains(why, "[events]") || !strings.Contains(why, "change feed") {
		t.Fatalf("an ignored section: %s", why)
	}
	if why := feed.Missing(nil, absent); !strings.Contains(why, "404") {
		t.Fatalf("a probe that gets 404: %s", why)
	}
	plain, _ := Find("database")
	if why := plain.Missing([]string{"events"}, absent); why != "" {
		t.Fatalf("plain ReFHIR lacks nothing: %s", why)
	}
}

func TestDescribeAndWaits(t *testing.T) {
	s3, _ := Find("s3")
	got := s3.Describe("1.2.0", "aws-s3")
	if got.Status != "ran" || len(got.Options) != 2 || got.Options[0].Version != "1.2.0" || got.Options[1].Name != "store-aws" {
		t.Fatalf("%+v", got)
	}
	waits := WaitsFor()
	if arms := waits["S3-compatible object storage"]; len(arms) != 2 || arms[0] != "garage" || arms[1] != "s3" {
		t.Fatalf("%v", waits)
	}
}
