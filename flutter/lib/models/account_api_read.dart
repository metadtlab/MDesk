/// An authenticated list read may retry once, only with a different credential.
/// Keeping a cached account after failed refresh is not a successful recovery.
Future<T> readAccountApi<T>({
  required String accessToken,
  required Future<T> Function(String token) read,
  required bool Function(T response) isUnauthorized,
  required Future<void> Function() recover,
  required String Function() currentAccessToken,
  required bool Function() isCurrent,
  Duration timeout = const Duration(seconds: 15),
}) async {
  final response = await read(accessToken).timeout(timeout);
  if (!isCurrent() || !isUnauthorized(response)) return response;

  // A concurrent request may have already rotated the rejected credential.
  if (currentAccessToken() == accessToken) await recover();
  if (!isCurrent()) return response;
  final retryToken = currentAccessToken();
  if (retryToken.isEmpty || retryToken == accessToken) return response;
  return read(retryToken).timeout(timeout);
}
