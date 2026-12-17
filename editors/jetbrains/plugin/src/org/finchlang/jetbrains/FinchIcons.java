package org.finchlang.jetbrains;

import com.intellij.openapi.util.IconLoader;
import javax.swing.Icon;

/**
 * Lazy holder for the official Finch bird icon (automatically resolves
 * {@code /icons/finch_dark.svg} under dark IDE themes).
 */
final class FinchIcons {
    static final Icon FINCH = IconLoader.getIcon("/icons/finch.svg", FinchIcons.class);

    private FinchIcons() {}
}
