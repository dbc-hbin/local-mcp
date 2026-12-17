#![cfg(target_os = "macos")]

use objc2::rc::{Retained, autoreleasepool};
use objc2_foundation::NSString;
use objc2_natural_language::{NLEmbedding, NLLanguageEnglish};
use std::ptr::NonNull;

pub struct SentenceEmbedding(Retained<NLEmbedding>);

impl SentenceEmbedding {
    pub fn english() -> Option<Self> {
        if !objc2::available!(macos = 11.0) {
            return None;
        }
        autoreleasepool(|_| {
            // SAFETY: The selector is available on macOS 11+. The framework
            // owns the immutable language constant; the result is retained.
            unsafe { NLEmbedding::sentenceEmbeddingForLanguage(NLLanguageEnglish?) }.map(Self)
        })
    }

    pub fn vector(&self, text: &str) -> Option<Vec<f32>> {
        autoreleasepool(|_| {
            let string = NSString::from_str(text);
            // SAFETY: The retained embedding has a fixed dimension.
            let mut values = vec![0.0; unsafe { self.0.dimension() }];
            let output = NonNull::from(values.as_mut_slice()).cast();
            // SAFETY: getVector:forString: synchronously copies dimension
            // floats into this exclusively borrowed buffer and keeps no pointer.
            unsafe { self.0.getVector_forString(output, &string) }.then_some(values)
        })
    }
}
