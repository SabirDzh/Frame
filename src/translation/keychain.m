#import <Foundation/Foundation.h>
#import <Security/Security.h>

// Login keychain for a desktop application. Never opt into iCloud sync.
int frame_disk_credential(int operation, const char *service, uint8_t *bytes, size_t count) {
    @autoreleasepool {
        NSMutableDictionary *query = [@{
            (__bridge id)kSecClass: (__bridge id)kSecClassGenericPassword,
            (__bridge id)kSecAttrService: [NSString stringWithUTF8String:service],
            (__bridge id)kSecAttrAccount: @"Yandex Disk (VOT)"
        } mutableCopy];
        OSStatus status;
        if (operation == 2) {
            NSDictionary *value = @{(__bridge id)kSecValueData:[NSData dataWithBytes:bytes length:count]};
            status = SecItemUpdate((__bridge CFDictionaryRef)query, (__bridge CFDictionaryRef)value);
            if (status == errSecItemNotFound) {
                [query addEntriesFromDictionary:value];
                status = SecItemAdd((__bridge CFDictionaryRef)query, NULL);
            }
        } else if (operation == 3) {
            status = SecItemDelete((__bridge CFDictionaryRef)query);
        } else {
            if (operation == 0) {
                status = SecItemCopyMatching((__bridge CFDictionaryRef)query, NULL);
            } else {
                query[(__bridge id)kSecReturnData] = @YES;
                CFTypeRef result = NULL;
                status = SecItemCopyMatching((__bridge CFDictionaryRef)query, &result);
                NSData *value = CFBridgingRelease(result);
                if (status == errSecSuccess) {
                    if (value.length < 1 || value.length > count) return -1;
                    [value getBytes:bytes length:value.length];
                    return (int)value.length;
                }
            }
        }
        if (status == errSecItemNotFound) return 0;
        return status == errSecSuccess ? 1 : -1;
    }
}
