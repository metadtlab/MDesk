import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/company_approval_wait.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  test('only an opted-in, bound session identifies a company approval', () {
    final response = <String, dynamic>{
      'session_id': 42,
      'agent_company_notice': true,
      'owner_mdesk_id': '123',
      'remote_mdesk_id': '456',
      'cert_code': '0021',
      'stage': 'awaiting_approval',
    };
    String? key(Map<String, dynamic> data) =>
        companyApprovalSessionKey(data, ownerId: '123', certCode: '0021');
    expect(key(response), '123/42/0021/456');
    expect(key({...response, 'stage': 'ready'}), key(response));
    expect(key({...response, 'session_id': 43}), isNot(key(response)));
    for (final override in [
      {'agent_company_notice': false},
      {'agent_company_notice': null},
      {'owner_mdesk_id': 'other'},
      {'remote_mdesk_id': ''},
      {'cert_code': '0321'},
      {'session_id': 0},
    ]) {
      expect(key({...response, ...override}), isNull);
    }
  });

  testWidgets('waiting opens one modal and removes only its own route',
      (tester) async {
    final nav = GlobalKey<NavigatorState>();
    final stage = ValueNotifier('issued');
    addTearDown(stage.dispose);
    await tester.pumpWidget(MaterialApp(
      navigatorKey: nav,
      home: Scaffold(
          body: ValueListenableBuilder<String>(
        valueListenable: stage,
        builder: (_, value, __) => value.startsWith('waiting')
            ? const CompanyApprovalWaitModal(key: ValueKey('same-session'))
            : const SizedBox(),
      )),
    ));
    final notice = find.textContaining('피원격자에게 원격 승인');
    expect(notice, findsNothing);
    stage.value = 'waiting';
    await tester.pumpAndSettle();
    stage.value = 'waiting again';
    await tester.pumpAndSettle();
    expect(notice, findsOneWidget);
    await tester.tapAt(const Offset(2, 2));
    await nav.currentState!.maybePop();
    await tester.pumpAndSettle();
    expect(notice, findsOneWidget);

    showDialog<void>(
        context: tester.element(notice),
        builder: (_) => const AlertDialog(content: Text('다른 안내')));
    await tester.pumpAndSettle();
    stage.value = 'preparing';
    await tester.pumpAndSettle();
    expect(notice, findsNothing);
    expect(find.text('다른 안내'), findsOneWidget);
    nav.currentState!.pop();
    await tester.pumpAndSettle();
    expect(nav.currentState!.canPop(), isFalse);
  });
}
