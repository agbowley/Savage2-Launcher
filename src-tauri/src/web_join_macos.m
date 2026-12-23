#import <AppKit/AppKit.h>
#import <Carbon/Carbon.h>
extern void s2_receive_join_url(const char *);
@interface S2JoinURLReceiver : NSObject
- (void)receive:(NSAppleEventDescriptor *)event reply:(NSAppleEventDescriptor *)reply;
@end
@implementation S2JoinURLReceiver
- (void)receive:(NSAppleEventDescriptor *)event reply:(NSAppleEventDescriptor *)reply {
  NSString *url = [[event paramDescriptorForKeyword:keyDirectObject] stringValue];
  if (url && [url length] <= 64) s2_receive_join_url([url UTF8String]);
}
@end
void s2_register_join_url(void) {
  static S2JoinURLReceiver *receiver;
  receiver = [S2JoinURLReceiver new];
  [[NSAppleEventManager sharedAppleEventManager] setEventHandler:receiver
    andSelector:@selector(receive:reply:) forEventClass:kInternetEventClass andEventID:kAEGetURL];
}
