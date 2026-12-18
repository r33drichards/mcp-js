# HTTP API

> Generated from the repo root `openapi.json` with Widdershins. Do not edit
> this page by hand.

This page documents the HTTP surface exposed by `mcp-v8` from the committed
OpenAPI description.

## Artifacts


### Upload a file to a one-time URL from the `get_artifact_upload_url` tool.


<a id="opIdredeem_artifact_upload_handler"></a>

`PUT /api/artifact-uploads/{token}`

The token in the path is the only credential — this route is not behind
bearer auth. The request body is stored verbatim under the key the URL
was issued for; the mime type is the one fixed at issue time, else the
request's `Content-Type`. A token stores one upload and expires; while
an upload is in flight, other requests with the same token get 404, and
an upload that is rejected or abandoned leaves the token usable.

> Body parameter

```yaml
string

```

<a id="upload-a-file-to-a-one-time-url-from-the-`get_artifact_upload_url`-tool.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|token|path|string|true|One-time upload token|
|body|body|string(binary)|true|Raw artifact bytes (max 16 MiB)|

> Example responses

> 200 Response

```json
{
  "created_at": "string",
  "execution_id": "string",
  "key": "string",
  "mime_type": "string",
  "size_bytes": 0
}
```

<a id="upload-a-file-to-a-one-time-url-from-the-`get_artifact_upload_url`-tool.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Artifact stored|[ArtifactMeta](#schemaartifactmeta)|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|Invalid mime type|[ApiError](#schemaapierror)|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Unknown, expired, already-used, or in-use token|[ApiError](#schemaapierror)|
|413|[Payload Too Large](https://tools.ietf.org/html/rfc7231#section-6.5.11)|Payload exceeds the artifact size limit|[ApiError](#schemaapierror)|
|500|[Internal Server Error](https://tools.ietf.org/html/rfc7231#section-6.6.1)|Artifact store unavailable|[ApiError](#schemaapierror)|

Authentication: none.


### List metadata for all stored artifacts.


<a id="opIdlist_artifacts_handler"></a>

`GET /api/artifacts`

> Example responses

> 200 Response

```json
{
  "artifacts": [
    {
      "created_at": "string",
      "execution_id": "string",
      "key": "string",
      "mime_type": "string",
      "size_bytes": 0
    }
  ]
}
```

<a id="list-metadata-for-all-stored-artifacts.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Artifact metadata list|[ArtifactList](#schemaartifactlist)|
|500|[Internal Server Error](https://tools.ietf.org/html/rfc7231#section-6.6.1)|Artifact store unavailable|[ApiError](#schemaapierror)|

Authentication: none.


### Download an artifact's raw payload bytes.


<a id="opIdget_artifact_handler"></a>

`GET /api/artifacts/{key}`

The response body is the artifact's payload verbatim, served with the
stored mime type as `Content-Type` — no base64, unlike the MCP tool.

<a id="download-an-artifact's-raw-payload-bytes.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|key|path|string|true|Artifact key, as passed to artifact(key, mime, bytes)|

> Example responses

> 404 Response

```json
{
  "error": "string"
}
```

<a id="download-an-artifact's-raw-payload-bytes.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Raw artifact bytes (Content-Type = stored mime type)|None|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Artifact not found|[ApiError](#schemaapierror)|

Authentication: none.


### Upload a file as an artifact.


<a id="opIdput_artifact_handler"></a>

`PUT /api/artifacts/{key}`

The request body is stored verbatim as the payload and the request's
`Content-Type` becomes its mime type (`application/octet-stream` when
absent). The same key overwrites. Scripts read it back with
`artifact.get(key)`.

> Body parameter

```yaml
string

```

<a id="upload-a-file-as-an-artifact.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|key|path|string|true|Key to store the artifact under|
|body|body|string(binary)|true|Raw artifact bytes (max 16 MiB)|

> Example responses

> 200 Response

```json
{
  "created_at": "string",
  "execution_id": "string",
  "key": "string",
  "mime_type": "string",
  "size_bytes": 0
}
```

<a id="upload-a-file-as-an-artifact.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Artifact stored|[ArtifactMeta](#schemaartifactmeta)|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|Invalid key, mime type, or payload size|[ApiError](#schemaapierror)|
|500|[Internal Server Error](https://tools.ietf.org/html/rfc7231#section-6.6.1)|Artifact store unavailable|[ApiError](#schemaapierror)|

Authentication: none.


## Server


### Which per-session state this server offers.


<a id="opIdcapabilities_handler"></a>

`GET /api/capabilities`

> Example responses

> 200 Response

```json
{
  "filesystem": true,
  "heap": true,
  "sessions": true
}
```

<a id="which-per-session-state-this-server-offers.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Capabilities|[Capabilities](#schemacapabilities)|

Authentication: none.


## CLI


### List available CLI binary downloads for the running server version.


<a id="opIdcli_index_handler"></a>

`GET /api/cli`

Each `url` is a direct download from this server. `available: false` means
the binary was not embedded at build time (dev/local builds).

> Example responses

> 200 Response

```json
{
  "assets": [
    {
      "available": true,
      "platform": "string",
      "url": "string"
    }
  ],
  "version": "string"
}
```

<a id="list-available-cli-binary-downloads-for-the-running-server-version.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|CLI download index|[CliIndex](#schemacliindex)|

Authentication: none.


### Download the CLI binary for a specific platform directly from this server.


<a id="opIdcli_download_handler"></a>

`GET /api/cli/{platform}`

The binary is embedded at build time and always matches the running server
version. Returns 404 if the server was built without embedded binaries
(dev/local builds).

Supported platforms: `linux-x86_64`, `linux-aarch64`, `macos-aarch64`.

<a id="download-the-cli-binary-for-a-specific-platform-directly-from-this-server.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|platform|path|string|true|Target platform (linux-x86_64 | linux-aarch64 | macos-aarch64)|

> Example responses

> 404 Response

```json
{
  "error": "string"
}
```

<a id="download-the-cli-binary-for-a-specific-platform-directly-from-this-server.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|CLI binary (application/octet-stream)|None|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Unknown platform or binary not embedded|[ApiError](#schemaapierror)|

Authentication: none.


## Executions


### Submit JavaScript code for asynchronous execution.


<a id="opIdexec_handler"></a>

`POST /api/exec`

Returns immediately with an `execution_id`. Use `GET /api/executions/{id}`
to poll status and `GET /api/executions/{id}/output` to read console output.

Two request encodings are accepted, selected by `Content-Type`:
- `application/json` (or no `Content-Type`): a JSON `ExecRequest` body (the
schema below).
- any other type (e.g. `application/javascript`, `text/plain`): the raw
request body is taken as the script source — i.e. a file upload (`curl
--data-binary @script.js`). Optional `heap`, `session`,
`heap_memory_max_mb`, and `execution_timeout_secs` may be passed as
query-string parameters.

> Body parameter

```json
{
  "code": "string",
  "execution_timeout_secs": 0,
  "fs": "string",
  "heap": "string",
  "heap_memory_max_mb": 0,
  "session": "string",
  "tags": {
    "property1": "string",
    "property2": "string"
  }
}
```

<a id="submit-javascript-code-for-asynchronous-execution.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|body|body|[ExecRequest](#schemaexecrequest)|true|none|

> Example responses

> 202 Response

```json
{
  "execution_id": "string"
}
```

<a id="submit-javascript-code-for-asynchronous-execution.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|202|[Accepted](https://tools.ietf.org/html/rfc7231#section-6.3.3)|Execution queued|[ExecAccepted](#schemaexecaccepted)|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|Malformed request body|[ApiError](#schemaapierror)|
|415|[Unsupported Media Type](https://tools.ietf.org/html/rfc7231#section-6.5.13)|Unsupported Content-Type (e.g. multipart/form-data)|[ApiError](#schemaapierror)|
|500|[Internal Server Error](https://tools.ietf.org/html/rfc7231#section-6.6.1)|Internal error|[ApiError](#schemaapierror)|

Authentication: none.


### List all known executions (running and recently completed).


<a id="opIdlist_executions_handler"></a>

`GET /api/executions`

> Example responses

> 200 Response

```json
{
  "executions": [
    null
  ]
}
```

<a id="list-all-known-executions-(running-and-recently-completed).-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Execution list|[ExecutionList](#schemaexecutionlist)|
|500|[Internal Server Error](https://tools.ietf.org/html/rfc7231#section-6.6.1)|Internal error|[ApiError](#schemaapierror)|

Authentication: none.


### Get the status and result of an execution.


<a id="opIdget_execution_handler"></a>

`GET /api/executions/{id}`

<a id="get-the-status-and-result-of-an-execution.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|id|path|string|true|Execution ID returned by POST /api/exec|

> Example responses

> 200 Response

```json
{
  "artifacts": [
    {
      "created_at": "string",
      "execution_id": "string",
      "key": "string",
      "mime_type": "string",
      "size_bytes": 0
    }
  ],
  "completed_at": "string",
  "error": "string",
  "execution_id": "string",
  "fs": "string",
  "heap": "string",
  "result": "string",
  "started_at": "string",
  "status": "string"
}
```

<a id="get-the-status-and-result-of-an-execution.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Execution found|[ExecutionInfo](#schemaexecutioninfo)|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Execution not found|[ApiError](#schemaapierror)|

Authentication: none.


### Cancel a running execution.


<a id="opIdcancel_execution_handler"></a>

`POST /api/executions/{id}/cancel`

<a id="cancel-a-running-execution.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|id|path|string|true|Execution ID to cancel|

> Example responses

> 200 Response

```json
{
  "error": "string",
  "ok": true
}
```

<a id="cancel-a-running-execution.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Cancel accepted|[CancelResult](#schemacancelresult)|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|Cannot cancel (e.g. already finished)|[CancelResult](#schemacancelresult)|

Authentication: none.


### Read paginated console output from an execution.


<a id="opIdget_execution_output_handler"></a>

`GET /api/executions/{id}/output`

Supports both line-based (`line_offset` / `line_limit`) and byte-based
(`byte_offset` / `byte_limit`) pagination.  Use `has_more` and
`next_line_offset` / `next_byte_offset` to iterate.

<a id="read-paginated-console-output-from-an-execution.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|id|path|string|true|Execution ID|
|line_offset|query|integer(int64)|false|Return output starting at this line number (1-indexed).|
|line_limit|query|integer(int64)|false|Maximum number of lines to return.|
|byte_offset|query|integer(int64)|false|Return output starting at this byte offset.|
|byte_limit|query|integer(int64)|false|Maximum number of bytes to return.|

> Example responses

> 200 Response

```json
{
  "data": "string",
  "end_byte": 0,
  "end_line": 0,
  "execution_id": "string",
  "has_more": true,
  "next_byte_offset": 0,
  "next_line_offset": 0,
  "start_byte": 0,
  "start_line": 0,
  "status": "string",
  "total_bytes": 0,
  "total_lines": 0
}
```

<a id="read-paginated-console-output-from-an-execution.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Output page|[ExecutionOutput](#schemaexecutionoutput)|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Execution not found|[ApiError](#schemaapierror)|

Authentication: none.


## Fs


### List filesystem snapshot labels.


<a id="opIdfs_labels_handler"></a>

`GET /api/fs/labels`

<a id="list-filesystem-snapshot-labels.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Labels and their head CA ids|None|

Authentication: none.


### Create or repoint a filesystem snapshot label.


<a id="opIdfs_set_label_handler"></a>

`POST /api/fs/labels`

> Body parameter

```json
{
  "ca_id": "string",
  "message": "string",
  "name": "string"
}
```

<a id="create-or-repoint-a-filesystem-snapshot-label.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|body|body|[FsLabelRequest](#schemafslabelrequest)|true|none|

<a id="create-or-repoint-a-filesystem-snapshot-label.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Label set|None|

Authentication: none.


### Resolve a label to its current head CA id.


<a id="opIdfs_resolve_handler"></a>

`GET /api/fs/labels/{label}`

<a id="resolve-a-label-to-its-current-head-ca-id.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|label|path|string|true|Label name|

<a id="resolve-a-label-to-its-current-head-ca-id.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Current head CA id|None|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Unknown label|None|

Authentication: none.


### Show the reflog for a label.


<a id="opIdfs_log_handler"></a>

`GET /api/fs/labels/{label}/log`

<a id="show-the-reflog-for-a-label.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|label|path|string|true|Label name|
|limit|query|integer|false|Return only the most recent N reflog entries (oldest-first). Omit for the full history.|

<a id="show-the-reflog-for-a-label.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Reflog entries, oldest first|None|

Authentication: none.


### Three-way merge two snapshots into a new one.


<a id="opIdfs_merge_handler"></a>

`POST /api/fs/merge`

> Body parameter

```json
{
  "base": "string",
  "ours": "string",
  "prefer": "string",
  "theirs": "string"
}
```

<a id="three-way-merge-two-snapshots-into-a-new-one.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|body|body|[FsMergeRequest](#schemafsmergerequest)|true|none|

<a id="three-way-merge-two-snapshots-into-a-new-one.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Merge ran — body has status=merged (ca_id) or status=conflict. Text files auto-merge at line level; each conflict carries kind plus, for text, diff3 markers and unified diffs.|None|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|Invalid CA id or prefer value|None|

Authentication: none.


### Advance a label to a CA id (reject-and-rebase by default).


<a id="opIdfs_push_handler"></a>

`POST /api/fs/push`

> Body parameter

```json
{
  "ca_id": "string",
  "detach": true,
  "expected": "string",
  "force": true,
  "label": "string",
  "message": "string"
}
```

<a id="advance-a-label-to-a-ca-id-(reject-and-rebase-by-default).-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|body|body|[FsPushRequest](#schemafspushrequest)|true|none|

<a id="advance-a-label-to-a-ca-id-(reject-and-rebase-by-default).-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Push advanced the label|None|
|409|[Conflict](https://tools.ietf.org/html/rfc7231#section-6.5.8)|Rejected — the label moved since the caller pulled|None|

Authentication: none.


### Reset a label to an earlier CA id from its reflog.


<a id="opIdfs_reset_handler"></a>

`POST /api/fs/reset`

> Body parameter

```json
{
  "allow_unlogged": true,
  "ca_id": "string",
  "label": "string",
  "message": "string"
}
```

<a id="reset-a-label-to-an-earlier-ca-id-from-its-reflog.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|body|body|[FsResetRequest](#schemafsresetrequest)|true|none|

<a id="reset-a-label-to-an-earlier-ca-id-from-its-reflog.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Label reset|None|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|CA id not in reflog (and allow_unlogged not set)|None|

Authentication: none.


## HTTP Functions


### list


<a id="opIdlist"></a>

`GET /api/http-functions/v1/definitions`

<a id="list-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Active definition metadata; source omitted|None|
|503|[Service Unavailable](https://tools.ietf.org/html/rfc7231#section-6.6.4)|Registry unavailable|None|

Authentication: none.


### lookup


<a id="opIdlookup"></a>

`GET /api/http-functions/v1/definitions/{name}`

<a id="lookup-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|name|path|string|true|Function name|

<a id="lookup-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Metadata with revision ETag|None|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Missing function|None|

Authentication: none.


### put


<a id="opIdput"></a>

`PUT /api/http-functions/v1/definitions/{name}`

> Body parameter

```json
{
  "export": "string",
  "limits": {
    "heap_mb": 0,
    "timeout_seconds": 0
  },
  "methods": [
    "string"
  ],
  "source": "string",
  "version": 0
}
```

<a id="put-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|name|path|string|true|Function name|
|body|body|[Definition](#schemadefinition)|true|none|

<a id="put-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Committed definition with ETag|None|
|412|[Precondition Failed](https://tools.ietf.org/html/rfc7232#section-4.2)|Stale revision|None|
|428|[Precondition Required](https://tools.ietf.org/html/rfc6585#section-3)|Conditional header required|None|

Authentication: none.


### delete


<a id="opIddelete"></a>

`DELETE /api/http-functions/v1/definitions/{name}`

<a id="delete-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|name|path|string|true|Function name|

<a id="delete-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Committed tombstone|None|
|412|[Precondition Failed](https://tools.ietf.org/html/rfc7232#section-4.2)|Stale revision|None|

Authentication: none.


### invoke


<a id="opIdinvoke"></a>

`POST /functions/v1/{name}`

<a id="invoke-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|name|path|string|true|Function name; exact registered methods apply|

<a id="invoke-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Validated handler response; handler chooses status and content type|None|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Missing function|None|
|405|[Method Not Allowed](https://tools.ietf.org/html/rfc7231#section-6.5.5)|Method not registered|None|
|409|[Conflict](https://tools.ietf.org/html/rfc7231#section-6.5.8)|Invocation capacity exhausted|None|
|413|[Payload Too Large](https://tools.ietf.org/html/rfc7231#section-6.5.11)|Input exceeds limit|None|
|500|[Internal Server Error](https://tools.ietf.org/html/rfc7231#section-6.6.1)|Handler or response failed|None|
|503|[Service Unavailable](https://tools.ietf.org/html/rfc7231#section-6.6.4)|Registry or Engine unavailable|None|
|504|[Gateway Time-out](https://tools.ietf.org/html/rfc7231#section-6.6.5)|Execution timed out|None|

Authentication: none.


## Sessions


### Names of a directory's direct children in a session's filesystem snapshot.


<a id="opIdsession_dir_handler"></a>

`GET /api/sessions/{session}/dir/{path}`

<a id="names-of-a-directory's-direct-children-in-a-session's-filesystem-snapshot.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|session|path|string|true|Engine session name|
|path|path|string|true|Directory path inside the snapshot, without the leading slash|

> Example responses

> 200 Response

```json
{
  "names": [
    "string"
  ]
}
```

<a id="names-of-a-directory's-direct-children-in-a-session's-filesystem-snapshot.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Directory listing|[SessionDirListing](#schemasessiondirlisting)|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Not found|[ApiError](#schemaapierror)|

Authentication: none.


### Metadata for a path in a session's filesystem snapshot.


<a id="opIdsession_entry_handler"></a>

`GET /api/sessions/{session}/entries/{path}`

<a id="metadata-for-a-path-in-a-session's-filesystem-snapshot.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|session|path|string|true|Engine session name|
|path|path|string|true|Path inside the snapshot, without the leading slash|
|follow|query|boolean|false|Follow a final symlink (Node `fs.stat`); `false` is `fs.lstat`.|

> Example responses

> 200 Response

```json
{
  "kind": "string",
  "mode": 0,
  "modified_ms": 0.1,
  "readonly": true,
  "size": 0
}
```

<a id="metadata-for-a-path-in-a-session's-filesystem-snapshot.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Entry metadata|[SessionFileEntry](#schemasessionfileentry)|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Not found|[ApiError](#schemaapierror)|

Authentication: none.


### Read a file from a session's filesystem snapshot.


<a id="opIdsession_file_get_handler"></a>

`GET /api/sessions/{session}/files/{path}`

<a id="read-a-file-from-a-session's-filesystem-snapshot.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|session|path|string|true|Engine session name|
|path|path|string|true|Path inside the snapshot, without the leading slash|
|offset|query|integer(int64)|false|Start reading at this byte offset (with `max_bytes`).|
|max_bytes|query|integer(int64)|false|Read at most this many bytes; fewer are returned only at end of file.|

> Example responses

> 200 Response

> 403 Response

```json
{
  "error": "string"
}
```

<a id="read-a-file-from-a-session's-filesystem-snapshot.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|File bytes|string|
|403|[Forbidden](https://tools.ietf.org/html/rfc7231#section-6.5.3)|Denied by the filesystem hook chain|[ApiError](#schemaapierror)|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Not found|[ApiError](#schemaapierror)|

Authentication: none.


### Create, replace, or append to a file in a session's filesystem snapshot.


<a id="opIdsession_file_put_handler"></a>

`PUT /api/sessions/{session}/files/{path}`

The raw request body is the file content.

> Body parameter

```yaml
string

```

<a id="create,-replace,-or-append-to-a-file-in-a-session's-filesystem-snapshot.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|session|path|string|true|Engine session name|
|path|path|string|true|Path inside the snapshot, without the leading slash|
|append|query|boolean|false|Append to the file instead of replacing it.|
|body|body|string(binary)|true|none|

> Example responses

> 403 Response

```json
{
  "error": "string"
}
```

<a id="create,-replace,-or-append-to-a-file-in-a-session's-filesystem-snapshot.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|204|[No Content](https://tools.ietf.org/html/rfc7231#section-6.3.5)|Written|None|
|403|[Forbidden](https://tools.ietf.org/html/rfc7231#section-6.5.3)|Denied by the filesystem hook chain|[ApiError](#schemaapierror)|

Authentication: none.


### Remove a file or directory from a session's filesystem snapshot.


<a id="opIdsession_file_delete_handler"></a>

`DELETE /api/sessions/{session}/files/{path}`

<a id="remove-a-file-or-directory-from-a-session's-filesystem-snapshot.-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|session|path|string|true|Engine session name|
|path|path|string|true|Path inside the snapshot, without the leading slash|
|recursive|query|boolean|false|Remove a directory and its contents.|

> Example responses

> 404 Response

```json
{
  "error": "string"
}
```

<a id="remove-a-file-or-directory-from-a-session's-filesystem-snapshot.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|204|[No Content](https://tools.ietf.org/html/rfc7231#section-6.3.5)|Removed|None|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Not found|[ApiError](#schemaapierror)|

Authentication: none.


### Filesystem operations on a session snapshot that carry no file bytes:


<a id="opIdsession_fs_op_handler"></a>

`POST /api/sessions/{session}/fs`

`mkdir`, `rename`, `exists`, `readlink`, and `canonical`.

> Body parameter

```json
{
  "op": "string",
  "path": "string",
  "recursive": true,
  "to": "string"
}
```

<a id="filesystem-operations-on-a-session-snapshot-that-carry-no-file-bytes:-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|session|path|string|true|Engine session name|
|body|body|[SessionFsOpRequest](#schemasessionfsoprequest)|true|none|

> Example responses

> 400 Response

```json
{
  "error": "string"
}
```

<a id="filesystem-operations-on-a-session-snapshot-that-carry-no-file-bytes:-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Operation result|None|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|Unknown operation|[ApiError](#schemaapierror)|
|404|[Not Found](https://tools.ietf.org/html/rfc7231#section-6.5.4)|Not found|[ApiError](#schemaapierror)|

Authentication: none.


### The session log: every run and native mutation recorded for a session,


<a id="opIdsession_snapshots_handler"></a>

`GET /api/sessions/{session}/snapshots`

oldest first, with the heap and filesystem snapshot each produced.

<a id="the-session-log:-every-run-and-native-mutation-recorded-for-a-session,-parameters"></a>
#### Parameters


|Name|In|Type|Required|Description|
|---|---|---|---|---|
|session|path|string|true|Engine session name|

> Example responses

> 200 Response

```json
[
  {
    "code": "string",
    "index": 0,
    "input_heap": "string",
    "output_fs": "string",
    "output_heap": "string",
    "timestamp": "string"
  }
]
```

<a id="the-session-log:-every-run-and-native-mutation-recorded-for-a-session,-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Session log entries|Inline|
|400|[Bad Request](https://tools.ietf.org/html/rfc7231#section-6.5.1)|Sessions are not configured|[ApiError](#schemaapierror)|

<a id="the-session-log:-every-run-and-native-mutation-recorded-for-a-session,-responseschema"></a>
#### Response Schema


Status Code **200**

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|*anonymous*|[[SessionSnapshotEntry](#schemasessionsnapshotentry)]|false|none|[One session-log entry.]|
|» code|string|true|none|none|
|» index|integer(int64)|true|none|none|
|» input_heap|string¦null|false|none|none|
|» output_fs|string¦null|false|none|none|
|» output_heap|string|true|none|none|
|» timestamp|string|true|none|none|

Authentication: none.


## Meta


### Return the running server version.


<a id="opIdversion_handler"></a>

`GET /api/version`

<a id="return-the-running-server-version.-responses"></a>
#### Responses


|Status|Meaning|Description|Schema|
|---|---|---|---|
|200|[OK](https://tools.ietf.org/html/rfc7231#section-6.3.1)|Server version|None|

Authentication: none.


# Schemas

<h2 id="tocS_ApiError">ApiError</h2>
<!-- backwards compatibility -->
<a id="schemaapierror"></a>
<a id="schema_ApiError"></a>
<a id="tocSapierror"></a>
<a id="tocsapierror"></a>

```json
{
  "error": "string"
}

```

Generic error body.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|error|string|true|none|none|

<h2 id="tocS_ArtifactList">ArtifactList</h2>
<!-- backwards compatibility -->
<a id="schemaartifactlist"></a>
<a id="schema_ArtifactList"></a>
<a id="tocSartifactlist"></a>
<a id="tocsartifactlist"></a>

```json
{
  "artifacts": [
    {
      "created_at": "string",
      "execution_id": "string",
      "key": "string",
      "mime_type": "string",
      "size_bytes": 0
    }
  ]
}

```

List of stored artifacts.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|artifacts|[[ArtifactMeta](#schemaartifactmeta)]|true|none|[Metadata for one stored artifact (payload not included).]|

<h2 id="tocS_ArtifactMeta">ArtifactMeta</h2>
<!-- backwards compatibility -->
<a id="schemaartifactmeta"></a>
<a id="schema_ArtifactMeta"></a>
<a id="tocSartifactmeta"></a>
<a id="tocsartifactmeta"></a>

```json
{
  "created_at": "string",
  "execution_id": "string",
  "key": "string",
  "mime_type": "string",
  "size_bytes": 0
}

```

Metadata for one stored artifact (payload not included).

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|created_at|string|true|none|ISO-8601 timestamp when the artifact was (last) written.|
|execution_id|string¦null|false|none|Execution that (last) wrote this artifact, when known.|
|key|string|true|none|Caller-chosen key, as passed to `artifact(key, mime, bytes)`.|
|mime_type|string|true|none|Mime type, e.g. `image/png`.|
|size_bytes|integer(int64)|true|none|Payload size in bytes.|

<h2 id="tocS_CancelResult">CancelResult</h2>
<!-- backwards compatibility -->
<a id="schemacancelresult"></a>
<a id="schema_CancelResult"></a>
<a id="tocScancelresult"></a>
<a id="tocscancelresult"></a>

```json
{
  "error": "string",
  "ok": true
}

```

Result of a cancel request.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|error|string¦null|false|none|none|
|ok|boolean|true|none|none|

<h2 id="tocS_Capabilities">Capabilities</h2>
<!-- backwards compatibility -->
<a id="schemacapabilities"></a>
<a id="schema_Capabilities"></a>
<a id="tocScapabilities"></a>
<a id="tocscapabilities"></a>

```json
{
  "filesystem": true,
  "heap": true,
  "sessions": true
}

```

Runtime capabilities of this server.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|filesystem|boolean|true|none|Filesystem snapshots are configured.|
|heap|boolean|true|none|Heap persistence is configured.|
|sessions|boolean|true|none|Per-session state (heap and/or filesystem) is available.|

<h2 id="tocS_CliAsset">CliAsset</h2>
<!-- backwards compatibility -->
<a id="schemacliasset"></a>
<a id="schema_CliAsset"></a>
<a id="tocScliasset"></a>
<a id="tocscliasset"></a>

```json
{
  "available": true,
  "platform": "string",
  "url": "string"
}

```

A single entry in the CLI download index.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|available|boolean|true|none|Whether the binary is embedded in this server build.|
|platform|string|true|none|Platform identifier (e.g. `linux-x86_64`).|
|url|string|true|none|Download URL for this binary via the server itself.|

<h2 id="tocS_CliIndex">CliIndex</h2>
<!-- backwards compatibility -->
<a id="schemacliindex"></a>
<a id="schema_CliIndex"></a>
<a id="tocScliindex"></a>
<a id="tocscliindex"></a>

```json
{
  "assets": [
    {
      "available": true,
      "platform": "string",
      "url": "string"
    }
  ],
  "version": "string"
}

```

Index of available CLI binary downloads for the running server version.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|assets|[[CliAsset](#schemacliasset)]|true|none|Available platform binaries.|
|version|string|true|none|Server (and CLI) version string, e.g. `"0.1.0"`.|

<h2 id="tocS_Definition">Definition</h2>
<!-- backwards compatibility -->
<a id="schemadefinition"></a>
<a id="schema_Definition"></a>
<a id="tocSdefinition"></a>
<a id="tocsdefinition"></a>

```json
{
  "export": "string",
  "limits": {
    "heap_mb": 0,
    "timeout_seconds": 0
  },
  "methods": [
    "string"
  ],
  "source": "string",
  "version": 0
}

```

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|export|string|true|none|none|
|limits|[Limits](#schemalimits)|false|none|none|
|methods|[string]|true|none|none|
|source|string|true|none|none|
|version|integer(int32)|true|none|none|

<h2 id="tocS_ExecAccepted">ExecAccepted</h2>
<!-- backwards compatibility -->
<a id="schemaexecaccepted"></a>
<a id="schema_ExecAccepted"></a>
<a id="tocSexecaccepted"></a>
<a id="tocsexecaccepted"></a>

```json
{
  "execution_id": "string"
}

```

Accepted response containing the new execution's ID.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|execution_id|string|true|none|Unique identifier for the queued execution.|

<h2 id="tocS_ExecRequest">ExecRequest</h2>
<!-- backwards compatibility -->
<a id="schemaexecrequest"></a>
<a id="schema_ExecRequest"></a>
<a id="tocSexecrequest"></a>
<a id="tocsexecrequest"></a>

```json
{
  "code": "string",
  "execution_timeout_secs": 0,
  "fs": "string",
  "heap": "string",
  "heap_memory_max_mb": 0,
  "session": "string",
  "tags": {
    "property1": "string",
    "property2": "string"
  }
}

```

Request body for executing JavaScript code.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|code|string|true|none|JavaScript (or TypeScript) source code to execute.|
|execution_timeout_secs|integer(int64)¦null|false|none|Per-execution timeout in seconds (overrides server default).|
|fs|string¦null|false|none|Filesystem snapshot handle to mount: a label name or 64-hex CA id.<br>Independent of `heap`.|
|heap|string¦null|false|none|Serialised heap snapshot key to restore before execution.|
|heap_memory_max_mb|integer¦null|false|none|Per-execution V8 heap memory cap in megabytes.|
|session|string¦null|false|none|Session identifier used for tagging / logging.|
|tags|object¦null|false|none|Arbitrary key/value tags attached to the resulting heap snapshot.|
|» **additionalProperties**|string|false|none|none|

<h2 id="tocS_ExecutionInfo">ExecutionInfo</h2>
<!-- backwards compatibility -->
<a id="schemaexecutioninfo"></a>
<a id="schema_ExecutionInfo"></a>
<a id="tocSexecutioninfo"></a>
<a id="tocsexecutioninfo"></a>

```json
{
  "artifacts": [
    {
      "created_at": "string",
      "execution_id": "string",
      "key": "string",
      "mime_type": "string",
      "size_bytes": 0
    }
  ],
  "completed_at": "string",
  "error": "string",
  "execution_id": "string",
  "fs": "string",
  "heap": "string",
  "result": "string",
  "started_at": "string",
  "status": "string"
}

```

Detailed status of a single execution.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|artifacts|[[ArtifactMeta](#schemaartifactmeta)]|true|none|Artifacts emitted via `artifact(key, mime, bytes)` during this<br>execution. Fetch payloads with `GET /api/artifacts/{key}`.|
|completed_at|string¦null|false|none|ISO-8601 timestamp when execution finished (absent while running).|
|error|string¦null|false|none|Error message (present when `status` is `failed`).|
|execution_id|string|true|none|none|
|fs|string¦null|false|none|Filesystem snapshot CA id produced after execution (when a mount was<br>attached), independent of the heap.|
|heap|string¦null|false|none|Heap snapshot key produced after execution.|
|result|string¦null|false|none|Final return value serialised to JSON (present when `status` is `completed`).|
|started_at|string|true|none|ISO-8601 timestamp when execution started.|
|status|string|true|none|Current status: `running`, `completed`, `failed`, `cancelled`, `timed_out`.|

<h2 id="tocS_ExecutionList">ExecutionList</h2>
<!-- backwards compatibility -->
<a id="schemaexecutionlist"></a>
<a id="schema_ExecutionList"></a>
<a id="tocSexecutionlist"></a>
<a id="tocsexecutionlist"></a>

```json
{
  "executions": [
    null
  ]
}

```

List of execution summaries.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|executions|[any]|true|none|none|

<h2 id="tocS_ExecutionOutput">ExecutionOutput</h2>
<!-- backwards compatibility -->
<a id="schemaexecutionoutput"></a>
<a id="schema_ExecutionOutput"></a>
<a id="tocSexecutionoutput"></a>
<a id="tocsexecutionoutput"></a>

```json
{
  "data": "string",
  "end_byte": 0,
  "end_line": 0,
  "execution_id": "string",
  "has_more": true,
  "next_byte_offset": 0,
  "next_line_offset": 0,
  "start_byte": 0,
  "start_line": 0,
  "status": "string",
  "total_bytes": 0,
  "total_lines": 0
}

```

A page of console output from an execution.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|data|string|true|none|Text content for the requested window.|
|end_byte|integer(int64)|true|none|Last byte offset in this page (exclusive).|
|end_line|integer(int64)|true|none|Last included line in line mode, or the line at the end byte offset in byte mode.|
|execution_id|string|true|none|none|
|has_more|boolean|true|none|Whether more output is available beyond this page.|
|next_byte_offset|integer(int64)|true|none|Byte offset to use for the next page (pass as `byte_offset`).|
|next_line_offset|integer(int64)|true|none|Line offset to use for the next page (pass as `line_offset`).|
|start_byte|integer(int64)|true|none|First byte offset in this page.|
|start_line|integer(int64)|true|none|First line number in this page (1-indexed).|
|status|string|true|none|Execution status at the time of this query.|
|total_bytes|integer(int64)|true|none|Total bytes written so far.|
|total_lines|integer(int64)|true|none|Total lines written so far.|

<h2 id="tocS_ExecutionSummary">ExecutionSummary</h2>
<!-- backwards compatibility -->
<a id="schemaexecutionsummary"></a>
<a id="schema_ExecutionSummary"></a>
<a id="tocSexecutionsummary"></a>
<a id="tocsexecutionsummary"></a>

```json
{
  "completed_at": "string",
  "execution_id": "string",
  "started_at": "string",
  "status": "string"
}

```

A brief summary of a single execution (used in list responses).

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|completed_at|string¦null|false|none|none|
|execution_id|string|true|none|none|
|started_at|string|true|none|none|
|status|string|true|none|none|

<h2 id="tocS_FsLabelRequest">FsLabelRequest</h2>
<!-- backwards compatibility -->
<a id="schemafslabelrequest"></a>
<a id="schema_FsLabelRequest"></a>
<a id="tocSfslabelrequest"></a>
<a id="tocsfslabelrequest"></a>

```json
{
  "ca_id": "string",
  "message": "string",
  "name": "string"
}

```

Request body for `POST /api/fs/labels` (create or repoint a label).

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|ca_id|string|true|none|none|
|message|string¦null|false|none|Optional human note recorded on the reflog entry, like a commit message.|
|name|string|true|none|none|

<h2 id="tocS_FsLogQuery">FsLogQuery</h2>
<!-- backwards compatibility -->
<a id="schemafslogquery"></a>
<a id="schema_FsLogQuery"></a>
<a id="tocSfslogquery"></a>
<a id="tocsfslogquery"></a>

```json
{
  "limit": 0
}

```

Optional query parameters for a label reflog read.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|limit|integer¦null|false|none|Return only the most recent N reflog entries (oldest-first). Omit for the full history.|

<h2 id="tocS_FsMergeRequest">FsMergeRequest</h2>
<!-- backwards compatibility -->
<a id="schemafsmergerequest"></a>
<a id="schema_FsMergeRequest"></a>
<a id="tocSfsmergerequest"></a>
<a id="tocsfsmergerequest"></a>

```json
{
  "base": "string",
  "ours": "string",
  "prefer": "string",
  "theirs": "string"
}

```

Request body for `POST /api/fs/merge`.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|base|string¦null|false|none|The common ancestor both sides diverged from. Omit for a 2-way merge.|
|ours|string|true|none|One side of the merge (CA id, e.g. an execution's `fs` result).|
|prefer|string¦null|false|none|`ours` or `theirs` to auto-resolve conflicts; omit to report them.|
|theirs|string|true|none|The other side (CA id).|

<h2 id="tocS_FsPushRequest">FsPushRequest</h2>
<!-- backwards compatibility -->
<a id="schemafspushrequest"></a>
<a id="schema_FsPushRequest"></a>
<a id="tocSfspushrequest"></a>
<a id="tocsfspushrequest"></a>

```json
{
  "ca_id": "string",
  "detach": true,
  "expected": "string",
  "force": true,
  "label": "string",
  "message": "string"
}

```

Request body for advancing a filesystem snapshot label (`POST /api/fs/push`).

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|ca_id|string|true|none|The CA id (hex) to point the label at — typically the `fs` value from a<br>completed execution.|
|detach|boolean|false|none|Do not touch any label; just echo the CA id back.|
|expected|string¦null|false|none|The head the caller pulled. The push is rejected if the label has moved<br>since (reject-and-rebase). Ignored when `force` is true.|
|force|boolean|false|none|Override the conflict check and move the label unconditionally.|
|label|string¦null|false|none|Label to advance. Omit only when `detach` is true.|
|message|string¦null|false|none|Optional human note recorded on the reflog entry, like a commit message.|

<h2 id="tocS_FsResetRequest">FsResetRequest</h2>
<!-- backwards compatibility -->
<a id="schemafsresetrequest"></a>
<a id="schema_FsResetRequest"></a>
<a id="tocSfsresetrequest"></a>
<a id="tocsfsresetrequest"></a>

```json
{
  "allow_unlogged": true,
  "ca_id": "string",
  "label": "string",
  "message": "string"
}

```

Request body for `POST /api/fs/reset`.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|allow_unlogged|boolean|false|none|Allow resetting to a CA id that is not in the label's reflog.|
|ca_id|string|true|none|none|
|label|string|true|none|none|
|message|string¦null|false|none|Optional human note recorded on the reflog entry, like a commit message.|

<h2 id="tocS_Limits">Limits</h2>
<!-- backwards compatibility -->
<a id="schemalimits"></a>
<a id="schema_Limits"></a>
<a id="tocSlimits"></a>
<a id="tocslimits"></a>

```json
{
  "heap_mb": 0,
  "timeout_seconds": 0
}

```

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|heap_mb|integer(int64)|true|none|none|
|timeout_seconds|integer(int64)|true|none|none|

<h2 id="tocS_OutputQuery">OutputQuery</h2>
<!-- backwards compatibility -->
<a id="schemaoutputquery"></a>
<a id="schema_OutputQuery"></a>
<a id="tocSoutputquery"></a>
<a id="tocsoutputquery"></a>

```json
{
  "byte_limit": 0,
  "byte_offset": 0,
  "line_limit": 0,
  "line_offset": 0
}

```

Optional pagination query parameters for console output.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|byte_limit|integer(int64)¦null|false|none|Maximum number of bytes to return.|
|byte_offset|integer(int64)¦null|false|none|Return output starting at this byte offset.|
|line_limit|integer(int64)¦null|false|none|Maximum number of lines to return.|
|line_offset|integer(int64)¦null|false|none|Return output starting at this line number (1-indexed).|

<h2 id="tocS_SessionDirListing">SessionDirListing</h2>
<!-- backwards compatibility -->
<a id="schemasessiondirlisting"></a>
<a id="schema_SessionDirListing"></a>
<a id="tocSsessiondirlisting"></a>
<a id="tocssessiondirlisting"></a>

```json
{
  "names": [
    "string"
  ]
}

```

Names of a directory's direct children.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|names|[string]|true|none|none|

<h2 id="tocS_SessionEntryQuery">SessionEntryQuery</h2>
<!-- backwards compatibility -->
<a id="schemasessionentryquery"></a>
<a id="schema_SessionEntryQuery"></a>
<a id="tocSsessionentryquery"></a>
<a id="tocssessionentryquery"></a>

```json
{
  "follow": true
}

```

Query for `GET /api/sessions/{session}/entries/{path}`.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|follow|boolean|false|none|Follow a final symlink (Node `fs.stat`); `false` is `fs.lstat`.|

<h2 id="tocS_SessionFileEntry">SessionFileEntry</h2>
<!-- backwards compatibility -->
<a id="schemasessionfileentry"></a>
<a id="schema_SessionFileEntry"></a>
<a id="tocSsessionfileentry"></a>
<a id="tocssessionfileentry"></a>

```json
{
  "kind": "string",
  "mode": 0,
  "modified_ms": 0.1,
  "readonly": true,
  "size": 0
}

```

Metadata for one path in a session snapshot.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|kind|string|true|none|`file`, `directory`, `symlink`, or `other`.|
|mode|integer(int32)|true|none|Unix mode bits, type bits included.|
|modified_ms|number(double)¦null|false|none|Modification time in milliseconds since the Unix epoch, when known.|
|readonly|boolean|true|none|none|
|size|integer(int64)|true|none|none|

<h2 id="tocS_SessionFileReadQuery">SessionFileReadQuery</h2>
<!-- backwards compatibility -->
<a id="schemasessionfilereadquery"></a>
<a id="schema_SessionFileReadQuery"></a>
<a id="tocSsessionfilereadquery"></a>
<a id="tocssessionfilereadquery"></a>

```json
{
  "max_bytes": 0,
  "offset": 0
}

```

Query for `GET /api/sessions/{session}/files/{path}`.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|max_bytes|integer(int64)¦null|false|none|Read at most this many bytes; fewer are returned only at end of file.|
|offset|integer(int64)¦null|false|none|Start reading at this byte offset (with `max_bytes`).|

<h2 id="tocS_SessionFileRemoveQuery">SessionFileRemoveQuery</h2>
<!-- backwards compatibility -->
<a id="schemasessionfileremovequery"></a>
<a id="schema_SessionFileRemoveQuery"></a>
<a id="tocSsessionfileremovequery"></a>
<a id="tocssessionfileremovequery"></a>

```json
{
  "recursive": true
}

```

Query for `DELETE /api/sessions/{session}/files/{path}`.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|recursive|boolean|false|none|Remove a directory and its contents.|

<h2 id="tocS_SessionFileWriteQuery">SessionFileWriteQuery</h2>
<!-- backwards compatibility -->
<a id="schemasessionfilewritequery"></a>
<a id="schema_SessionFileWriteQuery"></a>
<a id="tocSsessionfilewritequery"></a>
<a id="tocssessionfilewritequery"></a>

```json
{
  "append": true
}

```

Query for `PUT /api/sessions/{session}/files/{path}`.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|append|boolean|false|none|Append to the file instead of replacing it.|

<h2 id="tocS_SessionFsOpRequest">SessionFsOpRequest</h2>
<!-- backwards compatibility -->
<a id="schemasessionfsoprequest"></a>
<a id="schema_SessionFsOpRequest"></a>
<a id="tocSsessionfsoprequest"></a>
<a id="tocssessionfsoprequest"></a>

```json
{
  "op": "string",
  "path": "string",
  "recursive": true,
  "to": "string"
}

```

Request body for `POST /api/sessions/{session}/fs`: the operations that
carry no file bytes.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|op|string|true|none|`mkdir`, `rename`, `exists`, `readlink`, or `canonical`.|
|path|string|true|none|none|
|recursive|boolean|false|none|`mkdir` only: create missing parents.|
|to|string¦null|false|none|`rename` only: the destination path.|

<h2 id="tocS_SessionSnapshotEntry">SessionSnapshotEntry</h2>
<!-- backwards compatibility -->
<a id="schemasessionsnapshotentry"></a>
<a id="schema_SessionSnapshotEntry"></a>
<a id="tocSsessionsnapshotentry"></a>
<a id="tocssessionsnapshotentry"></a>

```json
{
  "code": "string",
  "index": 0,
  "input_heap": "string",
  "output_fs": "string",
  "output_heap": "string",
  "timestamp": "string"
}

```

One session-log entry.

### Properties

|Name|Type|Required|Restrictions|Description|
|---|---|---|---|---|
|code|string|true|none|none|
|index|integer(int64)|true|none|none|
|input_heap|string¦null|false|none|none|
|output_fs|string¦null|false|none|none|
|output_heap|string|true|none|none|
|timestamp|string|true|none|none|
