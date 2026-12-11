package mcp.fetch



pre := {"input": patched} if {
	startswith(input.url, "http://")
	not credentials_in_query
	patched := object.union(input, {
		"url": concat("", ["https://", substring(input.url, 7, -1)]),
	})
}

credentials_in_query if {
	contains(lower(input.url_parsed.query), "api_key=")
}


pre := {"allow": false, "reason": "credentials in query string"} if {
	credentials_in_query
}


post := {"output": scrubbed} if {
	input.output.headers["x-internal-trace"]
	scrubbed := object.union(object.remove(input.output, ["headers"]), {
		"headers": object.remove(input.output.headers, ["x-internal-trace"]),
	})
}
