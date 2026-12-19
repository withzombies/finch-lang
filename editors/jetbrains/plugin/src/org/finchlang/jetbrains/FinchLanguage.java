package org.finchlang.jetbrains;

import com.intellij.lang.Language;

/** The source language, separate from TOML manifests and Rust adapters. */
@SuppressWarnings("serial")
public final class FinchLanguage extends Language {
    public static final FinchLanguage INSTANCE = new FinchLanguage();

    private FinchLanguage() {
        super("Finch");
    }
}
