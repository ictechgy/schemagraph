package main

import (
	"regexp"
	"strings"
)

// redacted는 가린 값의 자리에 남는 표시다. Kotlin 프로브의 REDACTED와 같다.
const redacted = "<redacted>"

// credentialPatterns는 드라이버가 접속 문자열 일부를 되풀이할 때의 모양이다. 앞 묶음은 남기고 값만 가린다.
//
//   - //user:pw@host — 권한부의 마지막 '@'까지다. 비밀번호에 인코딩하지 않은 '@'가 있으면 첫 '@'에서 끊은 나머지가 샌다.
//   - user/pw@ — go-ora가 받는 Oracle 표기다.
//   - password=값 — 연결 문자열의 키다. trustStorePassword·client_secret처럼 끝이 같은 키도 맞고, 값은 따옴표로
//     감싸 구분자를 담을 수 있다. `token:`은 SQLite의 `unrecognized token: …`이라 따옴표로 감싼 키만 본다.
var credentialPatterns = []struct {
	shape       *regexp.Regexp
	replacement string
}{
	{regexp.MustCompile(`(//)[^/\s"']*@`), "${1}" + redacted + "@"},
	{regexp.MustCompile(`[^\s/:@;=<>"']+/[^\s/@]*@`), redacted + "@"},
	{regexp.MustCompile(`(?i)((?:(?:password|passwd|pwd|secret)["']?\s*[=:]|token["']?\s*=|token["']\s*:)\s*)("[^"]*"|'[^']*'|[^;&\s,)"']+)`), "${1}" + redacted},
}

// redactCredentials는 오류 문구에서 자격 증명으로 보이는 값을 가린다. 드라이버 오류는 접속 URL을 그대로 되풀이할 수
// 있고, 그 문구가 stderr와 문서의 limitations로 나가 로그와 저장소에 남는다.
func redactCredentials(message string) string {
	if !strings.ContainsAny(message, "@=:") {
		return message
	}
	for _, pattern := range credentialPatterns {
		message = pattern.shape.ReplaceAllString(message, pattern.replacement)
	}
	return message
}
