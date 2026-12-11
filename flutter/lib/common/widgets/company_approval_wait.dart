import 'package:flutter/material.dart';

/// Identifies the consent decision even when polling skips straight to ready.
String? companyApprovalSessionKey(
  Map<String, dynamic> response, {
  required String ownerId,
  required String certCode,
}) {
  final id = int.tryParse(response['session_id']?.toString() ?? '');
  final peer = response['remote_mdesk_id']?.toString().trim() ?? '';
  if (response['agent_company_notice'] != true ||
      id == null ||
      id <= 0 ||
      peer.isEmpty ||
      ownerId.isEmpty ||
      response['owner_mdesk_id'] != ownerId ||
      certCode.isEmpty ||
      response['cert_code'] != certCode) {
    return null;
  }
  return '$ownerId/$id/$certCode/$peer';
}

/// Mount only while the certificate's customer-side consent dialog is open.
class CompanyApprovalWaitModal extends StatefulWidget {
  const CompanyApprovalWaitModal({super.key});

  @override
  State<CompanyApprovalWaitModal> createState() =>
      _CompanyApprovalWaitModalState();
}

class _CompanyApprovalWaitModalState extends State<CompanyApprovalWaitModal> {
  DialogRoute<void>? _route;

  @override
  void initState() {
    super.initState();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      final route = DialogRoute<void>(
        context: context,
        barrierDismissible: false,
        builder: (context) {
          final colors = Theme.of(context).colorScheme;
          return PopScope(
            canPop: false,
            child: Dialog(
              insetPadding:
                  const EdgeInsets.symmetric(horizontal: 20, vertical: 16),
              child: ConstrainedBox(
                constraints: const BoxConstraints(maxWidth: 500),
                child: SingleChildScrollView(
                  padding:
                      const EdgeInsets.symmetric(horizontal: 28, vertical: 32),
                  child: Column(mainAxisSize: MainAxisSize.min, children: [
                    CircleAvatar(
                      radius: 28,
                      backgroundColor: colors.primaryContainer,
                      child: Icon(Icons.phonelink_lock_rounded,
                          size: 30, color: colors.onPrimaryContainer),
                    ),
                    const SizedBox(height: 20),
                    Semantics(
                      header: true,
                      liveRegion: true,
                      child: Text('피원격자에게 원격 승인을\n해 달라고 요청해 주세요.',
                          textAlign: TextAlign.center,
                          style: TextStyle(
                              fontSize: 28,
                              fontWeight: FontWeight.w700,
                              height: 1.35,
                              color: colors.onSurface)),
                    ),
                    const SizedBox(height: 12),
                    Text('상대방이 MDeskMini에서 ‘예’를 누르면 자동으로 연결됩니다.',
                        textAlign: TextAlign.center,
                        style: TextStyle(
                            fontSize: 16,
                            height: 1.5,
                            color: colors.onSurfaceVariant)),
                  ]),
                ),
              ),
            ),
          );
        },
      );
      _route = route;
      Navigator.of(context, rootNavigator: true).push(route);
    });
  }

  @override
  void dispose() {
    final route = _route;
    // Removal can happen during a build, including navigation or logout.
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (route != null && route.isActive) route.navigator?.removeRoute(route);
    });
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => const SizedBox.shrink();
}
