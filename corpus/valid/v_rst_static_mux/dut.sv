module v_rst_static_mux (
    input  logic clk_a,
    input  logic rst_n,
    input  logic scan_rst_n,
    input  logic test_mode,
    input  logic d_in,
    output logic q_out
);
    logic rs1, rs2;
    always_ff @(posedge clk_a or negedge rst_n) begin
        if (!rst_n) begin rs1 <= 1'b0; rs2 <= 1'b0; end
        else        begin rs1 <= 1'b1; rs2 <= rs1;  end
    end

    wire eff_rst_n = test_mode ? scan_rst_n : rs2;
    always_ff @(posedge clk_a or negedge eff_rst_n) begin
        if (!eff_rst_n) q_out <= 1'b0;
        else            q_out <= d_in;
    end
endmodule
