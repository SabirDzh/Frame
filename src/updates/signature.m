#import <Foundation/Foundation.h>
#import <Security/Security.h>

// PKCS#1 DER public key, SHA-256, RSA-3072. No access to the Keychain.
bool frame_verify_update(const uint8_t *key, const uint8_t *digest, const uint8_t *signature) {
    @autoreleasepool {
        NSDictionary *params = @{(__bridge id)kSecAttrKeyType: (__bridge id)kSecAttrKeyTypeRSA,
                                 (__bridge id)kSecAttrKeyClass: (__bridge id)kSecAttrKeyClassPublic};
        SecKeyRef publicKey = SecKeyCreateWithData(
            (__bridge CFDataRef)[NSData dataWithBytes:key length:398],
            (__bridge CFDictionaryRef)params, NULL);
        if (!publicKey) return false;
        bool valid = SecKeyVerifySignature(
            publicKey, kSecKeyAlgorithmRSASignatureDigestPKCS1v15SHA256,
            (__bridge CFDataRef)[NSData dataWithBytes:digest length:32],
            (__bridge CFDataRef)[NSData dataWithBytes:signature length:384], NULL);
        CFRelease(publicKey);
        return valid;
    }
}
