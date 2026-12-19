package org.finchlang.jetbrains;

import static org.finchlang.jetbrains.FinchCommand.Operation;

import com.intellij.openapi.options.ConfigurationException;
import com.intellij.openapi.options.SettingsEditor;
import com.intellij.openapi.ui.ComboBox;
import com.intellij.ui.components.JBCheckBox;
import com.intellij.ui.components.JBTextField;
import com.intellij.util.ui.FormBuilder;
import javax.swing.JComponent;

final class FinchSettingsEditor extends SettingsEditor<FinchRunConfiguration> {
    private final ComboBox<Operation> mode = new ComboBox<>(Operation.values());
    private final JBTextField manifest = new JBTextField("finch.toml");
    private final JBTextField member = new JBTextField();
    private final JBTextField binary = new JBTextField();
    private final JBTextField arguments = new JBTextField();
    private final JBCheckBox workspace = new JBCheckBox("All workspace members");
    private final JBCheckBox release = new JBCheckBox("Release profile (Debug always builds the debug profile)");
    private final JBCheckBox terminal = new JBCheckBox("Emulate terminal in Run console");

    @Override
    protected JComponent createEditor() {
        manifest.getEmptyText().setText("Absolute or project-relative path");
        member.getEmptyText().setText("Default package");
        binary.getEmptyText().setText("Default binary");
        arguments.getEmptyText().setText("Quote arguments containing spaces");
        mode.addActionListener(e -> update());
        workspace.addActionListener(e -> update());
        update();
        return FormBuilder.createFormBuilder()
                .addLabeledComponent("Command", mode)
                .addLabeledComponent("Manifest", manifest)
                .addComponentToRightColumn(workspace)
                .addLabeledComponent("Package", member)
                .addLabeledComponent("Binary", binary)
                .addLabeledComponent("Program arguments", arguments)
                .addComponentToRightColumn(release)
                .addComponentToRightColumn(terminal)
                .getPanel();
    }

    private void update() {
        Operation command = (Operation) mode.getSelectedItem();
        workspace.setEnabled(command != Operation.RUN);
        boolean all = workspace.isEnabled() && workspace.isSelected();
        member.setEnabled(!all);
        binary.setEnabled(!all && command != null && command.supportsBinary());
        arguments.setEnabled(command == Operation.RUN);
        terminal.setEnabled(command == Operation.RUN);
        release.setEnabled(command != Operation.LINT);
    }

    @Override
    protected void resetEditorFrom(FinchRunConfiguration config) {
        FinchCommand value = config.command();
        mode.setSelectedItem(value.operation());
        manifest.setText(value.manifest());
        member.setText(value.packageName());
        binary.setText(value.binary());
        arguments.setText(value.arguments());
        workspace.setSelected(value.workspace());
        release.setSelected(value.release());
        terminal.setSelected(value.terminal());
        update();
    }

    @Override
    protected void applyEditorTo(FinchRunConfiguration config) throws ConfigurationException {
        FinchCommand value = new FinchCommand((Operation) mode.getSelectedItem(), manifest.getText().trim(),
                member.isEnabled() ? member.getText().trim() : "",
                binary.isEnabled() ? binary.getText().trim() : "",
                arguments.isEnabled() ? arguments.getText() : "",
                workspace.isEnabled() && workspace.isSelected(),
                release.isEnabled() && release.isSelected(),
                terminal.isEnabled() && terminal.isSelected());
        String problem = value.validate();
        if (problem != null) throw new ConfigurationException(problem);
        config.configure(value);
    }
}
