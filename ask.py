import json, os, urllib.request

req = urllib.request.Request(
    "http://localhost:20128/v1/chat/completions",
    data=json.dumps({
        "model": "antigravity/gemini-3.8-flash-high",
        "messages": [{"role": "user", "content": "Xin chào"}],
    }).encode(),
    headers={
        "Content-Type": "application/json",
        "Authorization": "Bearer " + os.environ.get("API_KEY", "YOUR_API_KEY"),
    },
)
with urllib.request.urlopen(req) as r:
    print(json.load(r)["choices"][0]["message"]["content"])
