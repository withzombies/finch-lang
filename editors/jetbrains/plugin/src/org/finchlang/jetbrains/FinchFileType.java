package org.finchlang.jetbrains;

import com.intellij.openapi.fileTypes.LanguageFileType;
import javax.swing.Icon;

public final class FinchFileType extends LanguageFileType {
    public static final FinchFileType INSTANCE = new FinchFileType();

    private FinchFileType() {
        super(FinchLanguage.INSTANCE);
    }

    @Override public String getName() { return "Finch"; }
    @Override public String getDescription() { return "Finch source"; }
    @Override public String getDefaultExtension() { return "finch"; }
    @Override public Icon getIcon() { return FinchIcons.FINCH; }
}
