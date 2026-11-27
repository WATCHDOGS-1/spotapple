import Foundation
import MusicKit
import Security

private let keychainService = "com.spotapple.app"
private let stagingPlaylistName = "zzzSpotAppleCache"
private let allowedAccounts: Set<String> = [
    "apple_music_developer_token",
    "apple_music_user_token"
]

private func allocCStr(_ s: String) -> UnsafeMutablePointer<CChar>? {
    return strdup(s)
}

private func jsonString(_ dict: [String: Any]) -> UnsafeMutablePointer<CChar>? {
    guard let data = try? JSONSerialization.data(withJSONObject: dict, options: []),
          let str = String(data: data, encoding: .utf8) else {
        return allocCStr("{\"status\":\"error\",\"error\":\"json_encode_failed\"}")
    }
    return allocCStr(str)
}

private func hasMusicKitEntitlement() -> Bool {
    var code: SecCode?
    guard SecCodeCopySelf(SecCSFlags(), &code) == errSecSuccess, let selfCode = code else {
        return false
    }
    var staticCode: SecStaticCode?
    guard SecCodeCopyStaticCode(selfCode, SecCSFlags(), &staticCode) == errSecSuccess,
          let sc = staticCode else {
        return false
    }
    var infoCF: CFDictionary?
    let st = SecCodeCopySigningInformation(sc, SecCSFlags(rawValue: kSecCSSigningInformation), &infoCF)
    guard st == errSecSuccess, let info = infoCF as? [String: Any],
          let entitlements = info[kSecCodeInfoEntitlementsDict as String] as? [String: Any] else {
        return false
    }
    if let val = entitlements["com.apple.developer.musickit"] {
        if let b = val as? Bool { return b }
        return true
    }
    return false
}

private func readKeychainSecret(account: String) -> String? {
    guard allowedAccounts.contains(account) else { return nil }
    let query: [String: Any] = [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: keychainService,
        kSecAttrAccount as String: account,
        kSecReturnData as String: kCFBooleanTrue!,
        kSecMatchLimit as String: kSecMatchLimitOne
    ]
    var item: AnyObject?
    let status = SecItemCopyMatching(query as CFDictionary, &item)
    guard status == errSecSuccess,
          let data = item as? Data,
          let token = String(data: data, encoding: .utf8)?.trimmingCharacters(in: .whitespacesAndNewlines),
          !token.isEmpty else {
        return nil
    }
    return token
}

private func isValidStorefront(_ cc: String) -> Bool {
    let u = cc.trimmingCharacters(in: .whitespacesAndNewlines)
    return u.count == 2 && u.unicodeScalars.allSatisfy { CharacterSet.letters.contains($0) }
}

private func isValidDigits(_ s: String) -> Bool {
    !s.isEmpty && s.count <= 32 && s.unicodeScalars.allSatisfy { CharacterSet.decimalDigits.contains($0) }
}

private final class AsyncBox<V>: @unchecked Sendable {
    var value: V?
}

private func runAsyncSync<T: Sendable>(_ work: @escaping @Sendable () async -> T) -> T {
    let sem = DispatchSemaphore(value: 0)
    let box = AsyncBox<T>()
    Task.detached {
        box.value = await work()
        sem.signal()
    }
    sem.wait()
    return box.value!
}

private func dictToJson(_ dict: [String: Any]) -> String {
    guard let data = try? JSONSerialization.data(withJSONObject: dict, options: []),
          let str = String(data: data, encoding: .utf8) else {
        return "{\"status\":\"error\",\"error\":\"json_encode_failed\"}"
    }
    return str
}

private func mapMusicAuthStatus(_ status: MusicAuthorization.Status) -> String {
    switch status {
    case .authorized: return "authorized"
    case .denied: return "denied"
    case .restricted: return "restricted"
    case .notDetermined: return "notDetermined"
    @unknown default: return "unknown"
    }
}

@_cdecl("spotapple_swift_free_cstr")
public func spotapple_swift_free_cstr(_ ptr: UnsafeMutablePointer<CChar>?) {
    if let p = ptr {
        free(p)
    }
}

@_cdecl("spotapple_swift_probe_capabilities")
public func spotapple_swift_probe_capabilities() -> UnsafeMutablePointer<CChar>? {
    let entitled = hasMusicKitEntitlement()
    let authStatus = mapMusicAuthStatus(MusicAuthorization.currentStatus)
    let libReadAvail: Bool
    if #available(macOS 14.0, *) {
        libReadAvail = true
    } else {
        libReadAvail = false
    }
    let hasDev = readKeychainSecret(account: "apple_music_developer_token") != nil
    let hasUser = readKeychainSecret(account: "apple_music_user_token") != nil

    return jsonString([
        "status": "ok",
        "has_musickit_entitlement": entitled,
        "music_authorization_status": authStatus,
        "music_library_read_available": libReadAvail,
        "music_library_write_available": false,
        "system_music_player_available": false,
        "has_developer_token": hasDev,
        "has_user_token": hasUser
    ])
}

@_cdecl("spotapple_keychain_set_secret")
public func spotapple_keychain_set_secret(
    _ accountPtr: UnsafePointer<CChar>?,
    _ secretPtr: UnsafePointer<CChar>?
) -> Int32 {
    guard let aPtr = accountPtr, let sPtr = secretPtr else { return -1 }
    let account = String(cString: aPtr)
    let secret = String(cString: sPtr).trimmingCharacters(in: .whitespacesAndNewlines)
    guard allowedAccounts.contains(account), !secret.isEmpty, let data = secret.data(using: .utf8) else {
        return -2
    }
    let query: [String: Any] = [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: keychainService,
        kSecAttrAccount as String: account
    ]
    SecItemDelete(query as CFDictionary)
    var addQuery = query
    addQuery[kSecValueData as String] = data
    let st = SecItemAdd(addQuery as CFDictionary, nil)
    return st == errSecSuccess ? 0 : Int32(st)
}

@_cdecl("spotapple_keychain_has_secret")
public func spotapple_keychain_has_secret(_ accountPtr: UnsafePointer<CChar>?) -> Bool {
    guard let aPtr = accountPtr else { return false }
    let account = String(cString: aPtr)
    return readKeychainSecret(account: account) != nil
}

@_cdecl("spotapple_keychain_delete_secret")
public func spotapple_keychain_delete_secret(_ accountPtr: UnsafePointer<CChar>?) -> Int32 {
    guard let aPtr = accountPtr else { return -1 }
    let account = String(cString: aPtr)
    guard allowedAccounts.contains(account) else { return -2 }
    let query: [String: Any] = [
        kSecClass as String: kSecClassGenericPassword,
        kSecAttrService as String: keychainService,
        kSecAttrAccount as String: account
    ]
    let st = SecItemDelete(query as CFDictionary)
    return (st == errSecSuccess || st == errSecItemNotFound) ? 0 : Int32(st)
}

@_cdecl("spotapple_swift_musickit_search")
public func spotapple_swift_musickit_search(
    _ termPtr: UnsafePointer<CChar>?,
    _ limit: Int32
) -> UnsafeMutablePointer<CChar>? {
    guard let tPtr = termPtr else {
        return jsonString(["status": "error", "error": "null_term"])
    }
    let term = String(cString: tPtr).trimmingCharacters(in: .whitespacesAndNewlines)
    if term.isEmpty {
        return jsonString(["status": "error", "error": "empty_term"])
    }
    guard hasMusicKitEntitlement() else {
        return jsonString([
            "status": "entitlement_missing",
            "error": "com.apple.developer.musickit entitlement not present"
        ])
    }
    let capped = max(1, min(25, Int(limit)))
    let res = runAsyncSync { () -> String in
        if MusicAuthorization.currentStatus == .notDetermined {
            _ = await MusicAuthorization.request()
        }
        guard MusicAuthorization.currentStatus == .authorized else {
            return dictToJson(["status": "auth_denied", "error": mapMusicAuthStatus(MusicAuthorization.currentStatus)])
        }
        do {
            var req = MusicCatalogSearchRequest(term: term, types: [Song.self])
            req.limit = capped
            let resp = try await req.response()
            var items: [[String: Any]] = []
            for song in resp.songs {
                var item: [String: Any] = [
                    "id": song.id.rawValue,
                    "title": song.title,
                    "artist_name": song.artistName,
                    "album_title": song.albumTitle ?? "",
                    "duration_ms": Int((song.duration ?? 0) * 1000.0)
                ]
                if let url = song.url?.absoluteString {
                    item["url"] = url
                }
                items.append(item)
            }
            return dictToJson(["status": "ok", "items": items])
        } catch {
            return dictToJson(["status": "error", "error": "musickit_search_failed"])
        }
    }
    return allocCStr(res)
}

@_cdecl("spotapple_swift_api_catalog_search")
public func spotapple_swift_api_catalog_search(
    _ storefrontPtr: UnsafePointer<CChar>?,
    _ termPtr: UnsafePointer<CChar>?,
    _ limit: Int32
) -> UnsafeMutablePointer<CChar>? {
    guard let sPtr = storefrontPtr, let tPtr = termPtr else {
        return jsonString(["status": "error", "error": "null_arg"])
    }
    let storefront = String(cString: sPtr).lowercased()
    let term = String(cString: tPtr).trimmingCharacters(in: .whitespacesAndNewlines)
    guard isValidStorefront(storefront), !term.isEmpty else {
        return jsonString(["status": "error", "error": "invalid_input"])
    }
    guard let devToken = readKeychainSecret(account: "apple_music_developer_token") else {
        return jsonString(["status": "auth_unavailable", "error": "missing_developer_token"])
    }

    let capped = max(1, min(25, Int(limit)))
    let res = runAsyncSync { () -> String in
        var comps = URLComponents()
        comps.scheme = "https"
        comps.host = "api.music.apple.com"
        comps.path = "/v1/catalog/\(storefront)/search"
        comps.queryItems = [
            URLQueryItem(name: "term", value: term),
            URLQueryItem(name: "types", value: "songs"),
            URLQueryItem(name: "limit", value: String(capped))
        ]
        guard let url = comps.url else {
            return dictToJson(["status": "error", "error": "bad_url"])
        }
        var req = URLRequest(url: url, timeoutInterval: 4.0)
        req.httpMethod = "GET"
        req.setValue("Bearer \(devToken)", forHTTPHeaderField: "Authorization")

        do {
            let (data, resp) = try await URLSession.shared.data(for: req)
            let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
            if code == 401 || code == 403 {
                return dictToJson(["status": "auth_expired", "http_status": code])
            }
            if code == 429 {
                return dictToJson(["status": "rate_limited", "http_status": code])
            }
            if code < 200 || code >= 300 {
                return dictToJson(["status": "network_error", "http_status": code])
            }
            guard let root = try JSONSerialization.jsonObject(with: data) as? [String: Any],
                  let results = root["results"] as? [String: Any],
                  let songs = results["songs"] as? [String: Any],
                  let dataArr = songs["data"] as? [[String: Any]] else {
                return dictToJson(["status": "ok", "items": []])
            }
            var items: [[String: Any]] = []
            for entry in dataArr {
                guard let id = entry["id"] as? String,
                      let attrs = entry["attributes"] as? [String: Any],
                      let name = attrs["name"] as? String,
                      let artist = attrs["artistName"] as? String else {
                    continue
                }
                let album = attrs["albumName"] as? String ?? ""
                let durMs = attrs["durationInMillis"] as? Int ?? 0
                let urlStr = attrs["url"] as? String ?? ""
                items.append([
                    "id": id,
                    "title": name,
                    "artist_name": artist,
                    "album_title": album,
                    "duration_ms": durMs,
                    "url": urlStr
                ])
            }
            return dictToJson(["status": "ok", "items": items])
        } catch {
            return dictToJson(["status": "network_error", "error": "request_failed"])
        }
    }
    return allocCStr(res)
}

private func findOrCreateStagingPlaylist(devToken: String, userToken: String) async -> (playlistId: String?, status: String, code: Int) {
    guard let listUrl = URL(string: "https://api.music.apple.com/v1/me/library/playlists?limit=100") else {
        return (nil, "error", 0)
    }
    var listReq = URLRequest(url: listUrl, timeoutInterval: 4.0)
    listReq.httpMethod = "GET"
    listReq.setValue("Bearer \(devToken)", forHTTPHeaderField: "Authorization")
    listReq.setValue(userToken, forHTTPHeaderField: "Music-User-Token")

    do {
        let (data, resp) = try await URLSession.shared.data(for: listReq)
        let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
        if code == 401 || code == 403 {
            return (nil, "auth_expired", code)
        }
        if code == 429 {
            return (nil, "rate_limited", code)
        }
        if code < 200 || code >= 300 {
            return (nil, "network_error", code)
        }
        if let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let arr = root["data"] as? [[String: Any]] {
            for pl in arr {
                if let id = pl["id"] as? String,
                   let attrs = pl["attributes"] as? [String: Any],
                   let name = attrs["name"] as? String,
                   name == stagingPlaylistName {
                    return (id, "ok", code)
                }
            }
        }
    } catch {
        return (nil, "network_error", 0)
    }

    guard let createUrl = URL(string: "https://api.music.apple.com/v1/me/library/playlists") else {
        return (nil, "error", 0)
    }
    var createReq = URLRequest(url: createUrl, timeoutInterval: 5.0)
    createReq.httpMethod = "POST"
    createReq.setValue("Bearer \(devToken)", forHTTPHeaderField: "Authorization")
    createReq.setValue(userToken, forHTTPHeaderField: "Music-User-Token")
    createReq.setValue("application/json", forHTTPHeaderField: "Content-Type")
    let payload: [String: Any] = [
        "attributes": [
            "name": stagingPlaylistName,
            "description": "SpotApple temporary background playback staging playlist"
        ]
    ]
    createReq.httpBody = try? JSONSerialization.data(withJSONObject: payload, options: [])

    do {
        let (data, resp) = try await URLSession.shared.data(for: createReq)
        let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
        if code == 401 || code == 403 {
            return (nil, "auth_expired", code)
        }
        if code == 429 {
            return (nil, "rate_limited", code)
        }
        if code < 200 || code >= 300 {
            return (nil, "network_error", code)
        }
        if let root = try? JSONSerialization.jsonObject(with: data) as? [String: Any],
           let arr = root["data"] as? [[String: Any]],
           let firstId = arr.first?["id"] as? String {
            return (firstId, "ok", code)
        }
        return (nil, "error", code)
    } catch {
        return (nil, "network_error", 0)
    }
}

@_cdecl("spotapple_swift_api_stage_track")
public func spotapple_swift_api_stage_track(
    _ catalogIdPtr: UnsafePointer<CChar>?,
    _ cachedPlaylistIdPtr: UnsafePointer<CChar>?
) -> UnsafeMutablePointer<CChar>? {
    guard let cPtr = catalogIdPtr else {
        return jsonString(["status": "error", "error": "null_catalog_id"])
    }
    let catalogId = String(cString: cPtr).trimmingCharacters(in: .whitespacesAndNewlines)
    guard isValidDigits(catalogId) else {
        return jsonString(["status": "error", "error": "invalid_catalog_id"])
    }
    guard let devToken = readKeychainSecret(account: "apple_music_developer_token"),
          let userToken = readKeychainSecret(account: "apple_music_user_token") else {
        return jsonString(["status": "auth_unavailable", "error": "missing_tokens"])
    }

    let providedPlaylistId: String? = cachedPlaylistIdPtr.flatMap {
        let s = String(cString: $0).trimmingCharacters(in: .whitespacesAndNewlines)
        return s.isEmpty ? nil : s
    }

    let res = runAsyncSync { () -> String in
        var playlistId = providedPlaylistId
        if playlistId == nil {
            let found = await findOrCreateStagingPlaylist(devToken: devToken, userToken: userToken)
            if found.status != "ok" || found.playlistId == nil {
                return dictToJson(["status": found.status, "http_status": found.code])
            }
            playlistId = found.playlistId
        }
        guard let pid = playlistId,
              let escapedPid = pid.addingPercentEncoding(withAllowedCharacters: .urlPathAllowed),
              let url = URL(string: "https://api.music.apple.com/v1/me/library/playlists/\(escapedPid)/tracks") else {
            return dictToJson(["status": "error", "error": "invalid_playlist_id"])
        }

        var req = URLRequest(url: url, timeoutInterval: 5.0)
        req.httpMethod = "POST"
        req.setValue("Bearer \(devToken)", forHTTPHeaderField: "Authorization")
        req.setValue(userToken, forHTTPHeaderField: "Music-User-Token")
        req.setValue("application/json", forHTTPHeaderField: "Content-Type")
        let body: [String: Any] = [
            "data": [
                ["id": catalogId, "type": "songs"]
            ]
        ]
        req.httpBody = try? JSONSerialization.data(withJSONObject: body, options: [])

        do {
            let (_, resp) = try await URLSession.shared.data(for: req)
            let code = (resp as? HTTPURLResponse)?.statusCode ?? 0
            if code == 401 || code == 403 {
                return dictToJson(["status": "auth_expired", "http_status": code])
            }
            if code == 429 {
                return dictToJson(["status": "rate_limited", "http_status": code])
            }
            if code == 404 {
                return dictToJson(["status": "playlist_not_found", "http_status": code])
            }
            if code < 200 || code >= 300 {
                return dictToJson(["status": "network_error", "http_status": code])
            }
            return dictToJson(["status": "ok", "playlist_id": pid, "http_status": code])
        } catch {
            return dictToJson(["status": "network_error", "error": "request_failed"])
        }
    }
    return allocCStr(res)
}
