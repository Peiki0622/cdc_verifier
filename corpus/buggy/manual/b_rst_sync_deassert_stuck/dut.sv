module b_rst_sync_deassert_stuck (
    input  logic clk,
    input  logic raw_rst_n,
    input  logic d_in,
    output logic q_out
);
    logic rs1, rs2;
    always_ff @(posedge clk or negedge raw_rst_n) begin
        if (!raw_rst_n) begin rs1 <= 1'b0; rs2 <= 1'b0; end
        else            begin rs1 <= 1'b0; rs2 <= rs1;  end
    end

    always_ff @(posedge clk or negedge rs2) begin
        if (!rs2) q_out <= 1'b0;
        else      q_out <= d_in;
    end
endmodule
